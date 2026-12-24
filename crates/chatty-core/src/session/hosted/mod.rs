//! The hosted half of a conversation's transport: a turn run by a
//! `chatty-server` instead of in this process (AGE-298).
//!
//! [`SessionEvent`] stays the single contract. The server's wire events are a
//! serialization of it (AGE-281), so this client's whole job is to turn one
//! SSE body back into the same event sequence a local
//! [`AgentSession`](super::AgentSession) would have emitted, in the same
//! order. Nothing here invents a vocabulary of its own, and nothing here
//! interprets an event — the owner applies them exactly as it applies a local
//! turn's, which is what keeps a hosted conversation's persisted row the same
//! shape as a local one's.
//!
//! # What this does not do
//!
//! Approvals and clarifications are answered by a *separate* POST while the
//! SSE body is still open; the server addresses them to the very stores its
//! agent was built with. That is why the turn future and the resolve calls
//! are independent here, mirroring the local session where the owner resolves
//! through the store handles rather than through the turn.
//!
//! # Who the server thinks is asking
//!
//! A `chatty-server` answers every `/api` route with 401 unless the request
//! carries a bearer for a live login session (AGE-350, CX-0). The token is
//! the Hive sign-in's: the registry is the only issuer, and the server asks
//! it whose session a token belongs to. So a hosted conversation borrows the
//! process's [`HiveSession`] and every request here goes through
//! [`send_to_server`], which attaches its access token and retries once with
//! a refreshed one after a 401 (AGE-835). Signed out, the request goes out
//! bare and the 401 is reported as "sign in to Hive", not as a dead server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use hive_client::HiveSession;

use chatty_fabric::{ApprovalRequest, AskRequest};

use super::event::SessionEvent;
use super::{TurnInput, TurnKind};
use crate::models::clarification_store::ClarificationAnswer;
use crate::services::{StreamError, StreamErrorKind, extract_user_text};

mod drive;
mod frames;
mod server;

pub use frames::{BrokerRequest, HostedFrame, InputOutcome};
pub use server::{LOG_TARGET, SIGN_IN_TO_HIVE, connector_settings_url, error_code};
pub(crate) use server::{refused_body, send_to_server};

use drive::{drive_attach, drive_turn, upload_for_turn};
#[cfg(test)]
use frames::{MAX_SSE_FRAME_BYTES, SseTooLarge};
use frames::{SseFrames, decode_frame, held_elsewhere_message};
use server::log_refused;

/// How long to wait for the server to accept a turn before giving up. The
/// stream itself is not bounded here: chatty-core's own stall watchdog ends a
/// turn that yields nothing, and it runs on the server side of a hosted turn.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What the owner is told when a cloud turn's connection is gone and the turn
/// did not end. Shared by the turn and by `attach`.
const LOST_CONNECTION: &str =
    "Lost the connection to the cloud run. Reopen the conversation to pick it up again.";

/// A conversation whose turns run on a `chatty-server`.
///
/// Cheap to clone-ish and holds no turn state beyond the cancel flag: the
/// server owns the session, the stores and the history. What lives here is
/// only how to address it.
pub struct HostedSession {
    http: reqwest::Client,
    /// Base URL without a trailing slash.
    server_url: String,
    /// The conversation's id *on the server*, not the local one.
    remote_id: String,
    /// Armed for the duration of a turn, mirroring `AgentSession`. Set by
    /// [`cancel`](Self::cancel) so a caller that cancels between the POST and
    /// the first frame still stops the turn.
    cancel_flag: Option<Arc<AtomicBool>>,
    /// True from the moment a turn is handed out until its future finishes.
    ///
    /// Separate from `cancel_flag` because the two answer different questions:
    /// the cancel flag says "stop", and a turn that ended normally never sets
    /// it. Deriving "is a turn running" from the cancel flag would leave this
    /// session looking busy forever after its first turn, and refuse the
    /// second. The future clears it, which is why it is shared and not a
    /// `bool` — nothing holds `&mut self` by the time a turn ends.
    turn_active: Arc<AtomicBool>,
    /// The Hive sign-in whose access token authenticates every request, or
    /// `None` to send them bare (signed out, or a test against a server
    /// that does not check).
    auth: Option<Arc<HiveSession>>,
    /// How long a turn waits for the server to answer its POST. Only a test
    /// shortens it.
    accept_wait: std::time::Duration,
    /// Where the frames that are not a [`SessionEvent`] go (HX-2). Logging
    /// unless the owner installs its own with [`set_frame_sink`](Self::set_frame_sink).
    frame_sink: FrameSink,
    /// Where this conversation's file map and downloaded files live
    /// (HX-15). A turn's attachments are uploaded through the Hive files API
    /// before the turn is sent; with no directory, a turn with attachments is
    /// refused rather than sent without them.
    files_dir: Option<PathBuf>,
}

/// The owner's side channel for [`HostedFrame`]s that are not session events.
pub type FrameSink = Arc<dyn Fn(HostedFrame) + Send + Sync>;

fn log_frame(frame: HostedFrame) {
    tracing::debug!(?frame, "hosted frame outside the session event stream");
}

impl HostedSession {
    pub fn new(server_url: impl Into<String>, remote_id: impl Into<String>) -> Self {
        Self::with_client(reqwest::Client::new(), server_url, remote_id)
    }

    pub fn with_client(
        http: reqwest::Client,
        server_url: impl Into<String>,
        remote_id: impl Into<String>,
    ) -> Self {
        Self {
            http,
            server_url: normalize_base_url(server_url.into()),
            remote_id: remote_id.into(),
            cancel_flag: None,
            turn_active: Arc::new(AtomicBool::new(false)),
            auth: None,
            accept_wait: CONNECT_TIMEOUT,
            frame_sink: Arc::new(log_frame),
            files_dir: None,
        }
    }

    /// Upload each turn's attachments through the files API, keeping the
    /// map of what was uploaded in `dir` (HX-15).
    pub fn set_files_dir(&mut self, dir: Option<PathBuf>) {
        self.files_dir = dir;
    }

    /// Hand the frames that are not session events (broker approvals and
    /// questions, connector sign-in, the attach marker) to `sink`.
    pub fn set_frame_sink(&mut self, sink: FrameSink) {
        self.frame_sink = sink;
    }

    /// Authenticate every request as the user signed in to `auth`.
    pub fn with_auth(mut self, auth: Option<Arc<HiveSession>>) -> Self {
        self.auth = auth;
        self
    }

    /// Replace the sign-in requests authenticate with: a later sign-in, or a
    /// sign-out, applies to a conversation that is already hosted.
    pub fn set_auth(&mut self, auth: Option<Arc<HiveSession>>) {
        self.auth = auth;
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn remote_id(&self) -> &str {
        &self.remote_id
    }

    pub fn is_turn_active(&self) -> bool {
        self.turn_active.load(Ordering::Relaxed)
    }

    /// Start a turn on the server.
    ///
    /// Returns the turn as a future, like the local session: the caller spawns
    /// it and receives every outcome through `emit`, including the failures
    /// that happen before the stream opens. `TurnStarted` … `TurnEnded` is
    /// this client's guarantee as much as the session's, so a turn the server
    /// refuses is still a well-formed pair with an `Error` between them.
    pub fn begin_turn<F: FnMut(SessionEvent)>(
        &mut self,
        input: &TurnInput,
        emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        self.begin_turn_with_flag(input, Arc::new(AtomicBool::new(false)), emit)
    }

    /// [`begin_turn`](Self::begin_turn) with the owner's own cancellation
    /// token, for an owner that registers the turn before it can start (the
    /// desktop's `StreamManager`).
    pub fn begin_turn_with_flag<F: FnMut(SessionEvent)>(
        &mut self,
        input: &TurnInput,
        cancel_flag: Arc<AtomicBool>,
        mut emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        if self.is_turn_active() {
            bail!("a turn is already running");
        }

        // Attachments cross as files (HX-15), not as message content: each
        // is uploaded to the conversation before the turn is sent, and the
        // server renders it from the conversation's file list. llm-only
        // contents do not cross. A turn is refused when it has neither text
        // nor an attachment, or has attachments and nowhere to keep the map
        // of what was uploaded.
        let text = extract_user_text(&input.contents);
        if text.trim().is_empty()
            && input.attachments.is_empty()
            && input.kind != TurnKind::Regenerate
        {
            bail!("a hosted turn needs text or an attachment");
        }
        let uploads = if input.attachments.is_empty() || input.kind == TurnKind::Regenerate {
            None
        } else {
            let Some(dir) = self.files_dir.clone() else {
                bail!("attachments in a hosted conversation need a file cache to upload from");
            };
            Some((dir, input.attachments.clone()))
        };

        let is_follow_up = input.kind == TurnKind::ProtocolFollowUp;
        let body = turn_body(&text, &input.kind);
        let url = format!(
            "{}/api/conversations/{}/turns",
            self.server_url, self.remote_id
        );
        let http = self.http.clone();
        let auth = self.auth.clone();
        let accept_wait = self.accept_wait;
        let frame_sink = self.frame_sink.clone();
        let remote_id = self.remote_id.clone();
        self.cancel_flag = Some(cancel_flag.clone());
        self.turn_active.store(true, Ordering::Relaxed);
        let guard = TurnFlagGuard::new(self.turn_active.clone());

        Ok(async move {
            let mut guard = guard;
            emit(SessionEvent::TurnStarted);
            let uploaded = match uploads {
                Some((dir, paths)) => {
                    upload_for_turn(&http, auth.clone(), &url, &dir, &paths).await
                }
                None => Ok(()),
            };
            // The server's stream carries its own `TurnStarted` and
            // `TurnEnded` (the wire is a serialization of `SessionEvent`), so
            // forwarding both and adding ours would hand the owner two of each
            // and finalize the turn twice. The client's `TurnStarted` is
            // already out; the server's `TurnEnded` is the one, emitted where
            // the server put it so a `FollowUp` after it stays after it. Ours
            // is only for a turn the server never ended.
            let mut ended = false;
            let sent = {
                let mut forward = |event: SessionEvent| match event {
                    SessionEvent::TurnStarted => {}
                    SessionEvent::TurnEnded => {
                        if !ended {
                            ended = true;
                            guard.release();
                            emit(SessionEvent::TurnEnded);
                        }
                    }
                    other => emit(other),
                };
                match uploaded {
                    Ok(()) => {
                        drive_turn(
                            &http,
                            auth.as_deref(),
                            &url,
                            &remote_id,
                            body,
                            accept_wait,
                            &cancel_flag,
                            &mut forward,
                            &frame_sink,
                            is_follow_up,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                }
            };
            if let Err(error) = sent {
                if ended {
                    tracing::warn!(target: LOG_TARGET, remote_id, %error, "a hosted turn's stream failed after it ended");
                } else {
                    // The kind only: a refusal's message quotes the server's
                    // body, which the refusal's own line has the code of.
                    tracing::warn!(target: LOG_TARGET, remote_id, kind = ?error.kind, "a hosted turn failed");
                    emit(SessionEvent::Error(error));
                }
            }
            if !ended {
                // Released before `TurnEnded`, so an owner that starts the next
                // turn from its finalize — which the todo protocol's follow-up
                // does — is not refused by a turn that has already finished.
                guard.release();
                // The local session emits `TurnEnded` on every path, including
                // the ones where the stream never opened. A hosted turn that
                // the server never accepted must look the same to the owner,
                // or the frontend never finalizes and the user message
                // dangles.
                emit(SessionEvent::TurnEnded);
            }
        })
    }

    /// Stop the running turn. The POST is what actually stops the server's
    /// loop; the local flag stops this client draining frames for a turn the
    /// owner has already finalized.
    pub fn cancel(&self) -> impl Future<Output = ()> + use<> {
        if let Some(flag) = self.cancel_flag.as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!(
            "{}/api/conversations/{}/cancel",
            self.server_url, self.remote_id
        );
        let remote_id = self.remote_id.clone();
        async move {
            match send_to_server(auth.as_deref(), &url, || http.post(&url)).await {
                Ok(response) if !response.status().is_success() => {
                    log_refused("a turn's cancel", &remote_id, response).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, remote_id, error = format!("{error:#}"), "failed to cancel a hosted turn");
                }
            }
        }
    }

    /// Answer an `ApprovalRequested` raised by the turn in flight.
    pub fn resolve_approval(&self, id: &str, approved: bool) -> impl Future<Output = ()> + use<> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!(
            "{}/api/conversations/{}/approvals/{}",
            self.server_url, self.remote_id, id
        );
        let remote_id = self.remote_id.clone();
        async move {
            let body = serde_json::json!({ "approved": approved });
            match send_to_server(auth.as_deref(), &url, || http.post(&url).json(&body)).await {
                Ok(response) if !response.status().is_success() => {
                    log_refused("an approval", &remote_id, response).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, remote_id, error = format!("{error:#}"), "failed to resolve a hosted approval");
                }
            }
        }
    }

    /// Answer a `ClarificationRequested` raised by the turn in flight.
    pub fn resolve_clarification(
        &self,
        id: &str,
        answers: Vec<ClarificationAnswer>,
    ) -> impl Future<Output = ()> + use<> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!(
            "{}/api/conversations/{}/clarifications/{}",
            self.server_url, self.remote_id, id
        );
        let remote_id = self.remote_id.clone();
        async move {
            let body = serde_json::json!({ "answers": answers });
            match send_to_server(auth.as_deref(), &url, || http.post(&url).json(&body)).await {
                Ok(response) if !response.status().is_success() => {
                    log_refused("a clarification answer", &remote_id, response).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, remote_id, error = format!("{error:#}"), "failed to answer a hosted clarification");
                }
            }
        }
    }

    /// Join the turn that is already running on the server — one started
    /// from the web, another device, or this one before it lost its
    /// connection (HX-10).
    ///
    /// The server replays the frames the turn has produced so far and then
    /// follows it live, so this is the same `TurnStarted` … `TurnEnded` pair
    /// [`begin_turn`](Self::begin_turn) gives, with two differences. The
    /// server's own `TurnStarted`/`TurnEnded` frames are swallowed and
    /// replaced by this client's, so the pair is exactly one even across a
    /// reconnect. And whatever a reconnect replays that was already emitted
    /// is skipped: text by characters, every other event by count (the
    /// server compacts text deltas but never reorders or merges anything
    /// else), so a dropped connection that comes back shows no repeated
    /// output.
    ///
    /// A connection that drops or goes quiet for [`AttachTiming::idle`] is
    /// re-opened after a short wait, a handful of times, before the turn is
    /// reported lost. `accept_gap` says whether to follow a turn whose
    /// earliest frames the server no longer holds (`dropped > 0`): without it
    /// that replay cannot be trusted, so this ends at once with
    /// [`AttachOutcome::NeedsDetail`] and the owner fetches the conversation
    /// instead (and may attach again with `accept_gap`).
    pub fn attach<F: FnMut(SessionEvent)>(
        &mut self,
        cancel_flag: Arc<AtomicBool>,
        accept_gap: bool,
        emit: F,
    ) -> Result<impl Future<Output = AttachOutcome> + use<F>> {
        self.attach_with_timing(cancel_flag, accept_gap, AttachTiming::default(), emit)
    }

    fn attach_with_timing<F: FnMut(SessionEvent)>(
        &mut self,
        cancel_flag: Arc<AtomicBool>,
        accept_gap: bool,
        timing: AttachTiming,
        mut emit: F,
    ) -> Result<impl Future<Output = AttachOutcome> + use<F>> {
        if self.is_turn_active() {
            bail!("a turn is already running");
        }
        let url = format!(
            "{}/api/conversations/{}/turn/events",
            self.server_url, self.remote_id
        );
        let http = self.http.clone();
        let auth = self.auth.clone();
        let frame_sink = self.frame_sink.clone();
        let remote_id = self.remote_id.clone();
        self.cancel_flag = Some(cancel_flag.clone());
        self.turn_active.store(true, Ordering::Relaxed);
        let guard = TurnFlagGuard::new(self.turn_active.clone());

        Ok(async move {
            let mut guard = guard;
            emit(SessionEvent::TurnStarted);
            let outcome = drive_attach(
                &http,
                auth.as_deref(),
                &url,
                &remote_id,
                &cancel_flag,
                accept_gap,
                timing,
                &mut emit,
                &frame_sink,
            )
            .await;
            guard.release();
            emit(SessionEvent::TurnEnded);
            outcome
        })
    }

    /// The approvals and questions the conversation's run is waiting on
    /// (HX-11): what to show for an input raised before this client attached.
    pub fn fetch_inputs(&self) -> impl Future<Output = Result<Vec<PendingInput>>> + use<> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!(
            "{}/api/conversations/{}/inputs",
            self.server_url, self.remote_id
        );
        let remote_id = self.remote_id.clone();
        async move {
            let response = send_to_server(auth.as_deref(), &url, || http.get(&url)).await?;
            let status = response.status();
            if !status.is_success() {
                log_refused("the pending inputs", &remote_id, response).await;
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    bail!(SIGN_IN_TO_HIVE);
                }
                bail!("the server answered {status} for {url}");
            }
            let wire: Vec<PendingInputWire> = response
                .json()
                .await
                .with_context(|| format!("unexpected reply from {url}"))?;
            Ok(wire.into_iter().map(PendingInput::from).collect())
        }
    }

    /// Answer an input the run is waiting on, with the nonce it came with.
    /// A `409` means the input was settled already, here or elsewhere: that is
    /// an outcome, not a failure.
    pub fn answer_input(
        &self,
        id: &str,
        nonce: &str,
        answer: InputAnswer,
    ) -> impl Future<Output = AnswerOutcome> + use<> {
        let http = self.http.clone();
        let auth = self.auth.clone();
        let url = format!(
            "{}/api/conversations/{}/inputs/{}",
            self.server_url, self.remote_id, id
        );
        let body = match answer {
            InputAnswer::Approval(approved) => {
                serde_json::json!({ "nonce": nonce, "approved": approved })
            }
            InputAnswer::Answers(answers) => {
                let answers: Vec<chatty_fabric::Answer> = answers
                    .into_iter()
                    .map(|answer| chatty_fabric::Answer {
                        id: answer.id,
                        answer: answer.answer,
                        custom: answer.custom,
                    })
                    .collect();
                serde_json::json!({ "nonce": nonce, "answers": answers })
            }
        };
        let remote_id = self.remote_id.clone();
        async move {
            match send_to_server(auth.as_deref(), &url, || http.post(&url).json(&body)).await {
                Ok(response) if response.status().is_success() => AnswerOutcome::Accepted,
                Ok(response) if response.status() == reqwest::StatusCode::CONFLICT => {
                    AnswerOutcome::Stale
                }
                Ok(response) => {
                    let status = response.status();
                    log_refused("an input's answer", &remote_id, response).await;
                    if status == reqwest::StatusCode::UNAUTHORIZED {
                        AnswerOutcome::Failed(SIGN_IN_TO_HIVE.to_string())
                    } else {
                        AnswerOutcome::Failed(format!("the server answered {status}"))
                    }
                }
                Err(error) => {
                    tracing::warn!(target: LOG_TARGET, remote_id, error = format!("{error:#}"), "failed to answer a hosted input");
                    AnswerOutcome::Failed(format!("{error:#}"))
                }
            }
        }
    }
}

/// Clears a session's busy flag when the turn future that owns it is dropped,
/// so a dropped, never-polled or half-run future (Stop) cannot leave the
/// session refusing every later turn. `release` clears it early and marks it
/// done, so a later drop does not clear a flag the next turn has set.
struct TurnFlagGuard {
    flag: Arc<AtomicBool>,
    released: bool,
}

impl TurnFlagGuard {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            released: false,
        }
    }

    fn release(&mut self) {
        self.flag.store(false, Ordering::Relaxed);
        self.released = true;
    }
}

impl Drop for TurnFlagGuard {
    fn drop(&mut self) {
        if !self.released {
            self.flag.store(false, Ordering::Relaxed);
        }
    }
}

/// How an [`attach`](HostedSession::attach) ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The turn finished (or the owner cancelled). The server has the whole
    /// conversation now.
    Ended,
    /// No turn was running on the server (`204`): it finished before this
    /// client got there. Fetch the conversation to see how it ended.
    NotRunning,
    /// The server already has as many viewers attached as it allows (`429`).
    Busy,
    /// The server no longer holds the start of the turn, so its replay would
    /// leave a hole: fetch the conversation, then attach with `accept_gap`.
    NeedsDetail,
    /// The connection could not be kept; an `Error` event said so.
    Lost,
}

/// The waits [`HostedSession::attach`] uses. Separate so a test need not sit
/// through them.
#[derive(Debug, Clone, Copy)]
struct AttachTiming {
    /// A connection that delivers nothing for this long is replaced. The
    /// stream is otherwise unbounded, and a laptop that slept leaves a
    /// connection that never errors.
    idle: std::time::Duration,
    /// The wait before reconnect number one; each next one doubles it.
    backoff: std::time::Duration,
    /// Reconnects in a row that delivered nothing before giving up.
    retries: u32,
}

impl Default for AttachTiming {
    fn default() -> Self {
        Self {
            idle: std::time::Duration::from_secs(60),
            backoff: std::time::Duration::from_secs(1),
            retries: 5,
        }
    }
}

/// An approval or question the server's run is waiting on.
///
/// `Debug` leaves the nonce out: it authorizes the answer, so it must not
/// reach a log line.
#[derive(Clone, PartialEq)]
pub struct PendingInput {
    pub id: String,
    /// What the answer has to carry.
    pub nonce: String,
    pub request: BrokerRequest,
}

impl std::fmt::Debug for PendingInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingInput")
            .field("id", &self.id)
            .field("nonce", &REDACTED)
            .field("request", &self.request)
            .finish()
    }
}

/// What a `Debug` of a [`HostedFrame`] or [`PendingInput`] shows for a nonce.
const REDACTED: &str = "<redacted>";

/// The answer to a [`PendingInput`].
#[derive(Debug, Clone, PartialEq)]
pub enum InputAnswer {
    Approval(bool),
    Answers(Vec<ClarificationAnswer>),
}

/// What the server made of an [`InputAnswer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerOutcome {
    Accepted,
    /// `409`: already answered or withdrawn, here or on another device.
    Stale,
    Failed(String),
}

/// `GET …/inputs` rows: the request is externally tagged, so the kind is the
/// key.
#[derive(serde::Deserialize)]
struct PendingInputWire {
    id: String,
    nonce: String,
    request: PendingRequestWire,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum PendingRequestWire {
    Approval(ApprovalRequest),
    Question(AskRequest),
}

impl From<PendingInputWire> for PendingInput {
    fn from(wire: PendingInputWire) -> Self {
        PendingInput {
            id: wire.id,
            nonce: wire.nonce,
            request: match wire.request {
                PendingRequestWire::Approval(request) => BrokerRequest::Approval(request),
                PendingRequestWire::Question(request) => BrokerRequest::Question(request),
            },
        }
    }
}

/// The `kind` a [`TurnKind`] is called on the wire (AGE-281).
///
/// A client echoing a `FollowUp` back **must** say `protocol_follow_up`: a
/// `human` turn resets the server session's todo protocol and its recovery
/// budget, which is exactly what a follow-up must not do.
fn wire_turn_kind(kind: &TurnKind) -> &'static str {
    match kind {
        TurnKind::Human => "human",
        TurnKind::ProtocolFollowUp => "protocol_follow_up",
        TurnKind::Regenerate => "regenerate",
        TurnKind::Triggered { .. } => "triggered",
    }
}

/// The body of a hosted turn: its text and its [`TurnKind`] as the wire
/// names it. A triggered turn's `source`, `event_type` and `trust` go along
/// beside `kind`, so the server reads back the same kind (ADR-0026).
fn turn_body(text: &str, kind: &TurnKind) -> serde_json::Value {
    let mut body = serde_json::json!({
        "text": text,
        "kind": wire_turn_kind(kind),
    });
    if let (Some(object), Ok(serde_json::Value::Object(fields))) =
        (body.as_object_mut(), serde_json::to_value(kind))
    {
        object.extend(fields);
    }
    body
}

fn normalize_base_url(url: String) -> String {
    url.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests;
