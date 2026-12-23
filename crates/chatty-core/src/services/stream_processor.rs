use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use futures::StreamExt;
use tokio::sync::mpsc;

use crate::services::llm_service::{ResponseStream, StreamChunk};
use crate::services::shell_service::MAX_SHELL_CALL_TIMEOUT_SECONDS;
use crate::tools::invoke_agent_tool::{InvokeAgentProgress, InvokeAgentProgressSlot};

/// Outcome returned by [`StreamChunkHandler::on_chunk`] to control the stream loop.
pub enum ChunkAction {
    /// Continue processing the next chunk.
    Continue,
    /// Break out of the stream loop immediately.
    Break,
}

pub use crate::models::stream_error_kind::{
    StreamErrorKind, is_kept_failed_turn_note, kept_failed_turn_note,
};

/// A stream-ending error, classified once in core so every surface makes the
/// same recovery decision from `kind` instead of matching on `message`
/// (AGE-244 / D5). `message` stays around for display and logging.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct StreamError {
    pub kind: StreamErrorKind,
    pub message: String,
}

impl StreamError {
    pub fn new(kind: StreamErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Where a stream is running. The same `StreamErrorKind` is handled
/// differently by surface (AGE-244 / D5's policy table): headless retries
/// transport failures on a fixed schedule, interactive surfaces show the
/// error and let the human decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamSurface {
    Desktop,
    InteractiveTui,
    Headless,
}

/// What a surface should do about a stream-ending error of a given kind,
/// decided once so the desktop, interactive TUI and headless runner can't
/// drift (AGE-244 / D5).
#[derive(Clone, Debug, PartialEq)]
pub enum RecoveryAction {
    /// Retry after this delay. Surfaces without their own retry loop (the
    /// desktop's Auth case today just refreshes the token for the *next*
    /// request) may treat this as "attempt the local recovery action"
    /// rather than literally re-running the turn.
    Retry { after: std::time::Duration },
    /// Inject a follow-up prompt instead of ending the turn.
    Nudge,
    /// End the turn; the surface presents the error as-is.
    Stop,
}

/// Headless's existing retry budgets (`headless/recovery.rs`, pre-AGE-244),
/// now the policy's parameters for that surface instead of being duplicated
/// in `is_retryable_stream_error`/`recovery_attempt_limit_for_error`.
pub const HEADLESS_TRANSPORT_RETRY_ATTEMPTS: usize = 5;
pub const HEADLESS_MALFORMED_JSON_RETRY_ATTEMPTS: usize = 2;

/// How many times headless resumes a turn the stall watchdog ended before it
/// gives up. A briefly overloaded local server (vLLM, Ollama) goes quiet for
/// minutes and then recovers; with nobody there to "send a message to
/// continue", the run would otherwise end and lose its work. Each resume
/// already cost a full [`STALL_TIMEOUT`] of silence, so the budget is small.
pub const HEADLESS_STALL_RESUME_ATTEMPTS: usize = 2;

/// Decide what to do about a stream-ending error, per the D5 policy table.
///
/// `attempt` is how many recovery attempts have already been made for this
/// same error kind on this turn (0 for the first occurrence).
pub fn decide_recovery(
    kind: StreamErrorKind,
    surface: StreamSurface,
    attempt: usize,
) -> RecoveryAction {
    match kind {
        // Refresh (Azure) and retry the turn once, same on every surface.
        StreamErrorKind::Auth => {
            if attempt == 0 {
                RecoveryAction::Retry {
                    after: std::time::Duration::ZERO,
                }
            } else {
                RecoveryAction::Stop
            }
        }
        // A 4xx other than 401/403/429 is the provider refusing this
        // request: sent again unchanged it fails the same way (AGE-2178).
        // 408, 409 and 425 say "not now" rather than "not this", so they
        // keep the transport schedule below.
        StreamErrorKind::ProviderStatus(code)
            if (400..=499).contains(&code) && !matches!(code, 408 | 409 | 425) =>
        {
            RecoveryAction::Stop
        }
        // Headless retries on a fixed schedule (today's behaviour); the
        // desktop and interactive TUI show the error with no auto retry.
        StreamErrorKind::RateLimited
        | StreamErrorKind::ProviderStatus(_)
        | StreamErrorKind::Transport => match surface {
            StreamSurface::Headless if attempt < HEADLESS_TRANSPORT_RETRY_ATTEMPTS => {
                RecoveryAction::Retry {
                    after: std::time::Duration::from_secs(10 * (attempt as u64 + 1)),
                }
            }
            _ => RecoveryAction::Stop,
        },
        // One protocol nudge, same on every surface; headless counts it
        // against its own (smaller) recovery budget.
        StreamErrorKind::MalformedToolCall | StreamErrorKind::UnknownToolCall => {
            let limit = match surface {
                StreamSurface::Headless => HEADLESS_MALFORMED_JSON_RETRY_ATTEMPTS,
                StreamSurface::Desktop | StreamSurface::InteractiveTui => 1,
            };
            if attempt < limit {
                RecoveryAction::Nudge
            } else {
                RecoveryAction::Stop
            }
        }
        // Headless resumes a stalled turn right away (the silence was the
        // wait); interactive surfaces show the stall message and a human
        // decides whether to send "continue".
        StreamErrorKind::Stalled => match surface {
            StreamSurface::Headless if attempt < HEADLESS_STALL_RESUME_ATTEMPTS => {
                RecoveryAction::Retry {
                    after: std::time::Duration::ZERO,
                }
            }
            _ => RecoveryAction::Stop,
        },
        // Cancelled: finalize per D4, handled outside this path.
        // EmptyCompletion: the nudge already happened inside the turn
        // (AGE-401); a second empty answer is the error. Other: surface as
        // today.
        // BudgetExhausted: the whole tree stops (AGE-903).
        StreamErrorKind::Cancelled
        | StreamErrorKind::EmptyCompletion
        | StreamErrorKind::BudgetExhausted
        | StreamErrorKind::Other => RecoveryAction::Stop,
    }
}

/// Trait for handling stream chunks and progress events.
///
/// Both the GPUI and TUI frontends implement this trait to receive stream
/// events through their respective UI update mechanisms (GPUI entity updates
/// vs. channel-based event dispatch).
///
/// `on_chunk` is synchronous: nothing a handler does has to wait on I/O. The
/// Azure Entra token used to be refreshed here after a mid-stream 401, but it
/// is attached per request now (`AzureAuthHttpClient`, AGE-245). No `Send`
/// bound: the desktop's handler holds an `AsyncApp`, which is deliberately not
/// `Send`.
pub trait StreamChunkHandler {
    /// Called once when the stream loop starts (before the first chunk).
    fn on_stream_started(&mut self);

    /// Called for each LLM stream chunk. Return [`ChunkAction::Break`] to stop.
    fn on_chunk(&mut self, chunk: Result<StreamChunk>) -> Result<ChunkAction>;

    /// Called for each sub-agent progress event from `invoke_agent`.
    fn on_progress(&mut self, progress: InvokeAgentProgress);

    /// Called when the stream loop exits due to cancellation.
    fn on_cancelled(&mut self);

    /// Called after the stream loop finishes (whether normally or via error/cancel).
    ///
    /// Called exactly once per loop, on every exit path — including a
    /// handler error returned from `on_chunk`, which the loop still reports
    /// through its own `Result` after draining progress and calling this.
    fn on_stream_ended(&mut self);

    /// Called on each watchdog tick while a tool call runs and the stream is
    /// silent but still within its limit. Does not reset the stall clock.
    fn on_tool_wait(&mut self) {}
}

/// How often the stream loop wakes when the provider is yielding nothing.
///
/// Only bounds how quickly a cancellation or a stall is noticed. It is not a
/// poll of anything.
pub const STALL_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a stream may yield nothing before the turn is ended as stalled.
///
/// Generous on purpose: a long tool call (a build, a large fetch) is silence
/// from the stream's point of view, and cutting a live turn short is worse
/// than showing "working" for another minute.
pub const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// How long a stream may yield nothing while a tool call it announced has not
/// returned yet, per started call: calls in one step can run one after
/// another and their results arrive together, so the watchdog waits this
/// long times the calls started since the last result.
///
/// A tool runs between its `ToolCallStarted` chunk and its result, and the
/// stream is silent the whole time. `shell_execute` lets the model ask for up
/// to [`MAX_SHELL_CALL_TIMEOUT_SECONDS`] per command, so the plain
/// [`STALL_TIMEOUT`] would end a live turn three minutes into a ten-minute
/// test run. The shell's own timeout still bounds the command; this only
/// keeps the watchdog from firing first.
pub const TOOL_STALL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(MAX_SHELL_CALL_TIMEOUT_SECONDS as u64 + STALL_TIMEOUT.as_secs());

/// How often, at most, a turn reports that its model is still producing
/// output nothing renders — reasoning, a tool call's arguments — as an
/// [`InvokeAgentProgress::Heartbeat`] (AGE-932).
///
/// A worker inside one long model call sends its parent nothing else, and
/// the root's watchdog ([`TOOL_STALL_TIMEOUT`] while its `invoke_agent`
/// runs) would end the whole turn under a worker that is busy thinking. Far
/// below that timeout, so a heartbeat held back by the rate limit never
/// matters; far above a delta's spacing, so the wire carries one line per
/// interval, not one per token.
pub const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Divides every watchdog duration ([`STALL_TICK`], [`STALL_TIMEOUT`],
/// [`TOOL_STALL_TIMEOUT`], [`HEARTBEAT_INTERVAL`]) by its value, an integer
/// from 1 to 1000, in a process that has it in its environment. A test
/// seam, like `CHATTY_WORKER_EXE`: the swarm kit sets it on the workers it
/// spawns so a stall test runs in seconds with production's ratios
/// (AGE-932).
pub const STALL_SCALE_ENV: &str = "CHATTY_TEST_STALL_SCALE";

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// [`with_stall_scale`]'s divisor for the task it scopes.
    static STALL_SCALE: u32;
}

/// Run `future` with every watchdog duration divided by `scale`, as
/// [`STALL_SCALE_ENV`] does for a whole process: for a test whose root turn
/// shares its process with other tests (AGE-932).
#[cfg(any(test, feature = "test-support"))]
pub async fn with_stall_scale<F: std::future::Future>(scale: u32, future: F) -> F::Output {
    STALL_SCALE.scope(scale.clamp(1, 1000), future).await
}

/// The divisor [`with_stall_scale`] or [`STALL_SCALE_ENV`] set; 1 otherwise.
fn stall_scale() -> u32 {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(scale) = STALL_SCALE.try_with(|scale| *scale) {
        return scale;
    }
    static FROM_ENV: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
        let scale = std::env::var(STALL_SCALE_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .map_or(1, |scale| scale.clamp(1, 1000));
        // Once per process: a stray variable must not shorten every
        // watchdog silently.
        if scale != 1 {
            tracing::warn!(
                scale,
                "{STALL_SCALE_ENV} is set: every stall timeout and the heartbeat interval are divided by it"
            );
        }
        scale
    });
    *FROM_ENV
}

/// [`HEARTBEAT_INTERVAL`], under the stall scale.
pub fn heartbeat_interval() -> std::time::Duration {
    HEARTBEAT_INTERVAL / stall_scale()
}

/// At most one heartbeat per interval (AGE-932): [`due`](Self::due) says
/// yes to the first activity at least an interval after the throttle
/// started or last said yes. A call shorter than one interval therefore
/// sends none, and an ordinary delegation's frames stay what they were.
#[derive(Debug, Clone)]
pub struct HeartbeatThrottle {
    interval: std::time::Duration,
    last: std::time::Instant,
}

impl HeartbeatThrottle {
    /// One heartbeat per `interval`, counted from now;
    /// [`heartbeat_interval`] in production.
    pub fn every(interval: std::time::Duration) -> Self {
        Self::starting_at(std::time::Instant::now(), interval)
    }

    /// One heartbeat per `interval`, counted from `start`.
    pub fn starting_at(start: std::time::Instant, interval: std::time::Duration) -> Self {
        Self {
            interval,
            last: start,
        }
    }

    /// Whether activity at `now` should send a heartbeat; when it should,
    /// `now` starts the next interval.
    pub fn due(&mut self, now: std::time::Instant) -> bool {
        if now.saturating_duration_since(self.last) < self.interval {
            return false;
        }
        self.last = now;
        true
    }
}

/// The watchdog's timing, so a test can run it in milliseconds; production
/// callers go through [`run_stream_loop`], which uses the constants above.
#[derive(Debug, Clone, Copy)]
struct StallPolicy {
    tick: std::time::Duration,
    timeout: std::time::Duration,
    /// The timeout while a tool call is running.
    tool_timeout: std::time::Duration,
}

impl StallPolicy {
    const DEFAULT: Self = Self {
        tick: STALL_TICK,
        timeout: STALL_TIMEOUT,
        tool_timeout: TOOL_STALL_TIMEOUT,
    };

    /// [`DEFAULT`](Self::DEFAULT) under the stall scale (AGE-932).
    fn current() -> Self {
        let scale = stall_scale();
        Self {
            tick: Self::DEFAULT.tick / scale,
            timeout: Self::DEFAULT.timeout / scale,
            tool_timeout: Self::DEFAULT.tool_timeout / scale,
        }
    }
}

/// Whether `chunk` changes what the watchdog is waiting on: `Some(true)` once
/// the model has handed off a tool call (the tool is running now), and
/// `Some(false)` once a tool result or new model output shows the tool is
/// done. Bookkeeping chunks (usage, input echoes) leave it as it was: rig
/// reports a call's usage after its tool calls but before they run. The
/// limit is per started call ([`ToolWatch`] counts them), because calls in
/// one step can run one after another and their results arrive together.
fn tool_running_after(chunk: &StreamChunk) -> Option<bool> {
    match chunk {
        StreamChunk::ToolCallStarted { .. } => Some(true),
        StreamChunk::ToolCallResult { .. }
        | StreamChunk::ToolCallError { .. }
        | StreamChunk::Text(_)
        | StreamChunk::Reasoning(_)
        | StreamChunk::ToolCallDelta => Some(false),
        _ => None,
    }
}

/// What the watchdog knows about running tools, without a clock: whether a
/// tool is running, and how many calls started since the last result.
///
/// Calls in one step can run one after another while their results arrive
/// together, so the silence may last the sum of the calls.
#[derive(Debug, Default, Clone, Copy)]
struct ToolWatch {
    running: bool,
    started: u32,
}

impl ToolWatch {
    fn observe(&mut self, chunk: &StreamChunk) {
        if let Some(running) = tool_running_after(chunk) {
            self.running = running;
        }
        match chunk {
            StreamChunk::ToolCallStarted { .. } => self.started = self.started.saturating_add(1),
            // The results of a group arrive together. A `ToolCallDelta`
            // (the next call's arguments) leaves the count alone.
            StreamChunk::ToolCallResult { .. } | StreamChunk::ToolCallError { .. } => {
                self.started = 0
            }
            _ => {}
        }
    }

    /// The silence allowed now: `tool_timeout` per started call while a tool
    /// runs, `timeout` otherwise.
    fn limit(&self, stall: &StallPolicy) -> std::time::Duration {
        if self.running {
            stall.tool_timeout * self.started.max(1)
        } else {
            stall.timeout
        }
    }
}

/// Reported as a stream error when the watchdog above fires; `timeout` is
/// the one that fired ([`STALL_TIMEOUT`], or [`TOOL_STALL_TIMEOUT`] while a
/// tool call was running).
pub fn stalled_stream_message(timeout: std::time::Duration) -> String {
    format!(
        "The model stopped responding (no output for {}). The turn was ended \
         — send a message to continue.",
        describe_duration(timeout)
    )
}

/// "3 minutes", "13 minutes", "90 seconds": whole minutes when it divides.
fn describe_duration(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    let (n, unit) = if secs >= 60 && secs.is_multiple_of(60) {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{plural}")
}

/// Install a fresh progress sender into the shared slot, returning the receiver.
///
/// Both frontends need to install a progress channel before entering the stream
/// loop so that sub-agent events are routed to the correct receiver.
pub fn install_progress_channel(
    slot: &InvokeAgentProgressSlot,
) -> mpsc::UnboundedReceiver<InvokeAgentProgress> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut guard = slot.lock();
    *guard = Some(tx);
    rx
}

/// Run the main stream processing loop.
///
/// This is the core loop shared between the GPUI and TUI frontends. It
/// performs a biased `tokio::select!` between sub-agent progress events
/// and LLM stream chunks, checking the cancellation flag at the top of
/// each iteration.
///
/// The [`StreamChunkHandler`] receives all events and decides how to
/// forward them (GPUI → StreamManager entity, TUI → AppEvent channel).
pub async fn run_stream_loop(
    stream: &mut ResponseStream,
    progress_rx: &mut mpsc::UnboundedReceiver<InvokeAgentProgress>,
    cancel_flag: &Arc<AtomicBool>,
    handler: &mut impl StreamChunkHandler,
) -> Result<()> {
    run_stream_loop_with(
        stream,
        progress_rx,
        cancel_flag,
        handler,
        StallPolicy::current(),
    )
    .await
}

async fn run_stream_loop_with(
    stream: &mut ResponseStream,
    progress_rx: &mut mpsc::UnboundedReceiver<InvokeAgentProgress>,
    cancel_flag: &Arc<AtomicBool>,
    handler: &mut impl StreamChunkHandler,
    stall: StallPolicy,
) -> Result<()> {
    handler.on_stream_started();

    let mut last_activity = std::time::Instant::now();
    let mut tools = ToolWatch::default();
    let mut loop_result: Result<()> = Ok(());

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            handler.on_cancelled();
            break;
        }

        tokio::select! {
            biased;

            // A delegation's progress is activity, a worker's `Heartbeat`
            // included: a worker deep in one model call sends nothing else,
            // and its own watchdog bounds its silence (AGE-932).
            Some(progress) = progress_rx.recv() => {
                last_activity = std::time::Instant::now();
                handler.on_progress(progress);
            }

            // Wake periodically even when the provider yields nothing.
            //
            // `cancel_flag` is only read at the top of the loop and
            // `stream.next()` has no timeout, so a provider or tool that stops
            // yielding parked this loop indefinitely while the UI still showed
            // the turn as running (AGE-188).
            _ = tokio::time::sleep(stall.tick) => {
                if cancel_flag.load(Ordering::Relaxed) {
                    handler.on_cancelled();
                    break;
                }
                let timeout = tools.limit(&stall);
                if tools.running && last_activity.elapsed() < timeout {
                    handler.on_tool_wait();
                }
                if last_activity.elapsed() >= timeout {
                    tracing::warn!(
                        idle_secs = last_activity.elapsed().as_secs(),
                        "Stream produced nothing for too long; ending the turn as stalled"
                    );
                    // Capture rather than `?`: the turn must still reach
                    // `on_stream_ended` on this exit path (AGE-213).
                    if let Err(e) = handler.on_chunk(Ok(StreamChunk::Error(StreamError::new(
                        StreamErrorKind::Stalled,
                        stalled_stream_message(timeout),
                    )))) {
                        loop_result = Err(e);
                    }
                    break;
                }
            }

            // Any chunk counts, including `Reasoning` and `ToolCallDelta`,
            // which no frontend renders: a model thinking for minutes or
            // writing a long tool argument is busy, not stalled (AGE-453).
            chunk_result = stream.next() => {
                last_activity = std::time::Instant::now();
                match chunk_result {
                    Some(result) => {
                        if let Ok(chunk) = &result {
                            tools.observe(chunk);
                        }
                        // Capture rather than `?`, so a handler error still
                        // reaches `on_stream_ended` (AGE-213).
                        match handler.on_chunk(result) {
                            Ok(ChunkAction::Continue) => {}
                            Ok(ChunkAction::Break) => break,
                            Err(e) => {
                                loop_result = Err(e);
                                break;
                            }
                        }
                    }
                    None => break,
                }
            }
        }
    }

    // A sub-agent that finished just as the stream ended still has events
    // queued, and the loop stopped reading. Dropping them left the last line of
    // its progress row on screen forever, so drain before ending the turn.
    while let Ok(progress) = progress_rx.try_recv() {
        handler.on_progress(progress);
    }

    handler.on_stream_ended();
    loop_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::atomic::AtomicBool;

    // -------------------------------------------------------------------
    // Stall watchdog (AGE-188)
    // -------------------------------------------------------------------

    #[test]
    fn stall_watchdog_wakes_well_inside_its_timeout() {
        assert!(
            STALL_TICK < STALL_TIMEOUT,
            "the watchdog has to wake before it can fire"
        );
        assert!(
            STALL_TIMEOUT.as_secs() >= 60,
            "a long tool call is silence from the stream's point of view; \
             ending a live turn early is worse than showing 'working' longer"
        );
    }

    #[test]
    fn stalled_stream_message_says_what_happened_and_what_to_do() {
        let message = stalled_stream_message(STALL_TIMEOUT);
        assert!(message.contains("stopped responding"));
        assert!(message.contains("(no output for 3 minutes)"));
        assert!(message.contains("send a message"));
    }

    struct TestHandler {
        started: bool,
        ended: bool,
        cancelled: bool,
        chunks: Vec<StreamChunk>,
        progress_events: Vec<InvokeAgentProgress>,
        tool_waits: usize,
    }

    impl TestHandler {
        fn new() -> Self {
            Self {
                started: false,
                ended: false,
                cancelled: false,
                chunks: Vec::new(),
                progress_events: Vec::new(),
                tool_waits: 0,
            }
        }
    }

    impl StreamChunkHandler for TestHandler {
        fn on_tool_wait(&mut self) {
            self.tool_waits += 1;
        }

        fn on_stream_started(&mut self) {
            self.started = true;
        }

        fn on_chunk(&mut self, chunk: Result<StreamChunk>) -> Result<ChunkAction> {
            let chunk = chunk?;
            let is_done = matches!(chunk, StreamChunk::Done);
            let is_error = matches!(chunk, StreamChunk::Error(_));
            self.chunks.push(chunk);
            if is_done || is_error {
                Ok(ChunkAction::Break)
            } else {
                Ok(ChunkAction::Continue)
            }
        }

        fn on_progress(&mut self, progress: InvokeAgentProgress) {
            self.progress_events.push(progress);
        }

        fn on_cancelled(&mut self) {
            self.cancelled = true;
        }

        fn on_stream_ended(&mut self) {
            self.ended = true;
        }
    }

    #[tokio::test]
    async fn stream_loop_processes_text_and_done() {
        let chunks: Vec<Result<StreamChunk>> = vec![
            Ok(StreamChunk::Text("hello ".into())),
            Ok(StreamChunk::Text("world".into())),
            Ok(StreamChunk::Done),
        ];
        let mut stream: ResponseStream = Box::pin(futures::stream::iter(chunks));
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler)
            .await
            .unwrap();

        assert!(handler.started);
        assert!(handler.ended);
        assert!(!handler.cancelled);
        assert_eq!(handler.chunks.len(), 3);
        assert!(matches!(handler.chunks[0], StreamChunk::Text(ref t) if t == "hello "));
        assert!(matches!(handler.chunks[2], StreamChunk::Done));
    }

    /// AGE-453: a stream that carries only reasoning deltas for longer than
    /// the stall timeout is a busy model, not a stalled one. Before the fix
    /// `map_item` dropped those deltas, so this loop saw nothing and ended
    /// the turn as `Stalled` while the provider streamed the whole time.
    #[tokio::test]
    async fn reasoning_only_stream_is_not_a_stall() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_millis(60),
        };
        // 20 deltas, 10 ms apart: 200 ms of nothing but reasoning, more
        // than three timeouts long, then the answer.
        let chunks = futures::stream::iter(0..20)
            .then(|_| async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                Ok(StreamChunk::Reasoning("hmm ".into()))
            })
            .chain(futures::stream::iter(vec![
                Ok(StreamChunk::Text("42".into())),
                Ok(StreamChunk::Done),
            ]));
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        run_stream_loop_with(
            &mut stream,
            &mut progress_rx,
            &cancel_flag,
            &mut handler,
            stall,
        )
        .await
        .unwrap();

        assert!(
            !handler
                .chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error(e) if e.kind == StreamErrorKind::Stalled)),
            "a reasoning-only stream was ended as stalled: {:?}",
            handler.chunks
        );
        assert!(matches!(handler.chunks.last(), Some(StreamChunk::Done)));
        assert_eq!(
            handler
                .chunks
                .iter()
                .filter(|c| matches!(c, StreamChunk::Reasoning(_)))
                .count(),
            20
        );
    }

    /// The same policy still ends a genuinely silent stream, so the test
    /// above is not passing because the watchdog stopped firing.
    #[tokio::test]
    async fn silent_stream_is_still_a_stall() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_millis(60),
        };
        let mut stream: ResponseStream = Box::pin(futures::stream::pending());
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        run_stream_loop_with(
            &mut stream,
            &mut progress_rx,
            &cancel_flag,
            &mut handler,
            stall,
        )
        .await
        .unwrap();

        assert!(matches!(
            handler.chunks.last(),
            Some(StreamChunk::Error(e)) if e.kind == StreamErrorKind::Stalled
        ));
    }

    /// A tool that runs longer than the stall timeout (a long
    /// `shell_execute` with its own `timeout_seconds`) is a busy turn, not
    /// a stalled one: between `ToolCallStarted` and the result the watchdog
    /// waits for `tool_timeout` instead.
    #[tokio::test]
    async fn a_running_tool_gets_the_tool_timeout() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_secs(10),
        };
        let chunks = futures::stream::iter(vec![
            Ok(StreamChunk::ToolCallStarted {
                id: "call_1".into(),
                name: "shell_execute".into(),
            }),
            Ok(StreamChunk::ToolCallInput {
                id: "call_1".into(),
                arguments: "{}".into(),
            }),
        ])
        .chain(futures::stream::once(async {
            // Four stall timeouts of silence while the tool runs.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            Ok(StreamChunk::ToolCallResult {
                id: "call_1".into(),
                result: "ok".into(),
            })
        }))
        .chain(futures::stream::iter(vec![
            Ok(StreamChunk::Text("done".into())),
            Ok(StreamChunk::Done),
        ]));
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        run_stream_loop_with(
            &mut stream,
            &mut progress_rx,
            &cancel_flag,
            &mut handler,
            stall,
        )
        .await
        .unwrap();

        assert!(
            matches!(handler.chunks.last(), Some(StreamChunk::Done)),
            "a long-running tool was ended as stalled: {:?}",
            handler.chunks
        );
    }

    /// Once the tool has answered, silence is measured against the normal
    /// timeout again.
    #[tokio::test]
    async fn silence_after_a_tool_result_is_still_a_stall() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_secs(3600),
        };
        let chunks = futures::stream::iter(vec![
            Ok(StreamChunk::ToolCallStarted {
                id: "call_1".into(),
                name: "shell_execute".into(),
            }),
            Ok(StreamChunk::ToolCallResult {
                id: "call_1".into(),
                result: "ok".into(),
            }),
        ])
        .chain(futures::stream::pending());
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_loop_with(
                &mut stream,
                &mut progress_rx,
                &cancel_flag,
                &mut handler,
                stall,
            ),
        )
        .await
        .expect("the watchdog fell back to the tool timeout after the result")
        .unwrap();

        assert!(matches!(
            handler.chunks.last(),
            Some(StreamChunk::Error(e)) if e.kind == StreamErrorKind::Stalled
        ));
    }

    /// The message names the timeout that fired: a stall inside the
    /// extended tool-call window used to say "3 minutes" after thirteen.
    #[test]
    fn stalled_stream_message_names_the_tool_timeout() {
        let message = stalled_stream_message(TOOL_STALL_TIMEOUT);
        assert!(message.contains("(no output for 13 minutes)"), "{message}");
        assert!(stalled_stream_message(std::time::Duration::from_secs(90)).contains("90 seconds"));
        assert!(stalled_stream_message(std::time::Duration::from_secs(60)).contains("1 minute)"));
    }

    /// A tool that never answers stalls on the tool timeout, and the error
    /// says so rather than quoting the plain one.
    #[tokio::test]
    async fn a_stall_during_a_tool_call_reports_the_tool_timeout() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_secs(1),
        };
        let chunks = futures::stream::iter(vec![Ok(StreamChunk::ToolCallStarted {
            id: "call_1".into(),
            name: "shell_execute".into(),
        })])
        .chain(futures::stream::pending());
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_loop_with(
                &mut stream,
                &mut progress_rx,
                &cancel_flag,
                &mut handler,
                stall,
            ),
        )
        .await
        .expect("the watchdog fires on the tool timeout")
        .unwrap();

        match handler.chunks.last() {
            Some(StreamChunk::Error(e)) => {
                assert_eq!(e.kind, StreamErrorKind::Stalled);
                assert_eq!(e.message, stalled_stream_message(stall.tool_timeout));
                assert!(e.message.contains("1 second"), "{}", e.message);
            }
            other => panic!("expected a stall error, got {other:?}"),
        }
    }

    fn started(id: &str) -> StreamChunk {
        StreamChunk::ToolCallStarted {
            id: id.into(),
            name: "shell_execute".into(),
        }
    }

    fn result(id: &str) -> StreamChunk {
        StreamChunk::ToolCallResult {
            id: id.into(),
            result: "ok".into(),
        }
    }

    #[test]
    fn tool_watch_scales_the_limit_with_started_calls() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(1),
            timeout: std::time::Duration::from_secs(1),
            tool_timeout: std::time::Duration::from_secs(10),
        };
        let mut w = ToolWatch::default();
        assert_eq!(w.limit(&stall), stall.timeout);

        w.observe(&started("a"));
        assert_eq!(w.limit(&stall), stall.tool_timeout);

        // started, delta, started: two calls.
        let mut w = ToolWatch::default();
        w.observe(&started("a"));
        w.observe(&StreamChunk::ToolCallDelta);
        w.observe(&started("b"));
        assert_eq!(w.limit(&stall), stall.tool_timeout * 2);

        // started, then a delta: the model is writing again.
        let mut w = ToolWatch::default();
        w.observe(&started("a"));
        w.observe(&StreamChunk::ToolCallDelta);
        assert_eq!(w.limit(&stall), stall.timeout);

        // After a result: normal timeout; the next call counts as one.
        let mut w = ToolWatch::default();
        w.observe(&started("a"));
        w.observe(&started("b"));
        w.observe(&result("a"));
        assert_eq!(w.limit(&stall), stall.timeout);
        w.observe(&started("c"));
        assert_eq!(w.limit(&stall), stall.tool_timeout);
    }

    /// Two calls that run one after another are silent for the sum of
    /// both; the results arrive together.
    #[tokio::test]
    async fn two_started_calls_get_two_tool_timeouts() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_millis(100),
        };
        let chunks = futures::stream::iter(vec![Ok(started("a")), Ok(started("b"))])
            .chain(futures::stream::once(async {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                Ok(result("a"))
            }))
            .chain(futures::stream::iter(vec![
                Ok(result("b")),
                Ok(StreamChunk::Text("done".into())),
                Ok(StreamChunk::Done),
            ]));
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        run_stream_loop_with(
            &mut stream,
            &mut progress_rx,
            &cancel_flag,
            &mut handler,
            stall,
        )
        .await
        .unwrap();

        assert!(
            !handler
                .chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error(e) if e.kind == StreamErrorKind::Stalled)),
            "two calls in one step were ended as stalled: {:?}",
            handler.chunks
        );
        assert!(matches!(handler.chunks.last(), Some(StreamChunk::Done)));
    }

    /// AGE-3598: while a tool runs in silence the handler is told on each
    /// tick, and the stall still ends the turn.
    #[tokio::test]
    async fn a_silent_tool_run_calls_on_tool_wait_before_the_stall() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_millis(100),
        };
        let chunks =
            futures::stream::iter(vec![Ok(started("a"))]).chain(futures::stream::pending());
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut handler = TestHandler::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_loop_with(
                &mut stream,
                &mut progress_rx,
                &cancel_flag,
                &mut handler,
                stall,
            ),
        )
        .await
        .expect("the watchdog fires")
        .unwrap();
        assert!(handler.tool_waits >= 1, "waits: {}", handler.tool_waits);
        match handler.chunks.last() {
            Some(StreamChunk::Error(e)) => assert_eq!(e.kind, StreamErrorKind::Stalled),
            other => panic!("expected a stall error, got {other:?}"),
        }
    }

    /// Silence for ever after two started calls still stalls, and names
    /// twice the tool limit.
    #[tokio::test]
    async fn silence_after_two_started_calls_stalls_on_twice_the_limit() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_secs(1),
        };
        let chunks = futures::stream::iter(vec![Ok(started("a")), Ok(started("b"))])
            .chain(futures::stream::pending());
        let mut stream: ResponseStream = Box::pin(chunks);
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = TestHandler::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_loop_with(
                &mut stream,
                &mut progress_rx,
                &cancel_flag,
                &mut handler,
                stall,
            ),
        )
        .await
        .expect("the watchdog fires on twice the tool timeout")
        .unwrap();

        match handler.chunks.last() {
            Some(StreamChunk::Error(e)) => {
                assert_eq!(e.kind, StreamErrorKind::Stalled);
                assert_eq!(e.message, stalled_stream_message(stall.tool_timeout * 2));
            }
            other => panic!("expected a stall error, got {other:?}"),
        }
    }

    /// AGE-932: a worker's heartbeats keep the root's watchdog from ending a
    /// turn whose `invoke_agent` runs past the tool timeout; when they stop,
    /// the watchdog fires as before.
    #[tokio::test]
    async fn heartbeats_keep_a_long_delegation_alive() {
        let stall = StallPolicy {
            tick: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_millis(60),
            tool_timeout: std::time::Duration::from_millis(100),
        };
        let chunks = futures::stream::iter(vec![Ok(StreamChunk::ToolCallStarted {
            id: "call_1".into(),
            name: "invoke_agent".into(),
        })])
        .chain(futures::stream::pending());
        let mut stream: ResponseStream = Box::pin(chunks);
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        // Four tool timeouts of heartbeats, 40 ms apart, then silence.
        let beats = tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                let _ = progress_tx.send(InvokeAgentProgress::Heartbeat);
            }
            progress_tx
        });
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let started = std::time::Instant::now();
        let mut handler = TestHandler::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_loop_with(
                &mut stream,
                &mut progress_rx,
                &cancel_flag,
                &mut handler,
                stall,
            ),
        )
        .await
        .expect("the watchdog fires once the heartbeats stop")
        .unwrap();
        let _sender = beats.await.unwrap();

        assert!(
            started.elapsed() >= std::time::Duration::from_millis(400),
            "the turn was ended while heartbeats arrived: {:?}",
            started.elapsed()
        );
        assert!(matches!(
            handler.chunks.last(),
            Some(StreamChunk::Error(e)) if e.kind == StreamErrorKind::Stalled
        ));
        assert_eq!(handler.progress_events.len(), 10);
    }

    /// AGE-932: the rate limit says no within an interval of its start,
    /// yes once one has passed, and yes again an interval after the last
    /// yes — not after the last activity.
    #[test]
    fn heartbeat_throttle_allows_one_per_interval() {
        let interval = std::time::Duration::from_secs(30);
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + std::time::Duration::from_secs(secs);
        let mut throttle = HeartbeatThrottle::starting_at(t0, interval);

        assert!(!throttle.due(t0), "a short call sends none");
        assert!(!throttle.due(at(29)));
        assert!(throttle.due(at(30)), "an interval after the start");
        assert!(!throttle.due(at(31)));
        assert!(!throttle.due(at(59)));
        assert!(throttle.due(at(65)), "an interval after the last beat");
        assert!(!throttle.due(at(94)));
        // A clock that reads earlier than the last beat never beats.
        assert!(!throttle.due(t0));
    }

    /// AGE-932: the stall scale divides every watchdog duration, the
    /// heartbeat's included, so a scaled test keeps production's ratios.
    #[tokio::test]
    async fn the_stall_scale_divides_every_duration() {
        assert_eq!(heartbeat_interval(), HEARTBEAT_INTERVAL);
        let (policy, heartbeat) =
            with_stall_scale(60, async { (StallPolicy::current(), heartbeat_interval()) }).await;
        assert_eq!(policy.tick, STALL_TICK / 60);
        assert_eq!(policy.timeout, STALL_TIMEOUT / 60);
        assert_eq!(policy.tool_timeout, TOOL_STALL_TIMEOUT / 60);
        assert_eq!(heartbeat, HEARTBEAT_INTERVAL / 60);
        assert!(heartbeat < policy.timeout && policy.timeout < policy.tool_timeout);
    }

    #[test]
    fn the_tool_timeout_outlasts_the_longest_shell_call() {
        assert!(
            TOOL_STALL_TIMEOUT
                > std::time::Duration::from_secs(MAX_SHELL_CALL_TIMEOUT_SECONDS as u64),
            "the watchdog must not end a turn before shell_execute's own timeout fires"
        );
    }

    #[tokio::test]
    async fn stream_loop_respects_cancellation() {
        // Stream that never ends
        let mut stream: ResponseStream =
            Box::pin(futures::stream::pending::<Result<StreamChunk>>());
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(true)); // Pre-cancelled

        let mut handler = TestHandler::new();
        run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler)
            .await
            .unwrap();

        assert!(handler.started);
        assert!(handler.cancelled);
        assert!(handler.ended);
        assert!(handler.chunks.is_empty());
    }

    #[tokio::test]
    async fn install_progress_channel_replaces_sender() {
        let slot: InvokeAgentProgressSlot = Arc::new(Mutex::new(None));
        assert!(slot.lock().is_none());

        let _rx = install_progress_channel(&slot);
        assert!(slot.lock().is_some());
    }

    // -------------------------------------------------------------------
    // on_stream_ended runs on every exit path, including a handler error
    // (AGE-213 / finding A5)
    // -------------------------------------------------------------------

    struct ErroringHandler {
        started: bool,
        ended: bool,
        chunk_count: usize,
    }

    impl StreamChunkHandler for ErroringHandler {
        fn on_stream_started(&mut self) {
            self.started = true;
        }

        fn on_chunk(&mut self, chunk: Result<StreamChunk>) -> Result<ChunkAction> {
            chunk?;
            self.chunk_count += 1;
            if self.chunk_count == 2 {
                anyhow::bail!("handler exploded on the second chunk");
            }
            Ok(ChunkAction::Continue)
        }

        fn on_progress(&mut self, _progress: InvokeAgentProgress) {}

        fn on_cancelled(&mut self) {}

        fn on_stream_ended(&mut self) {
            self.ended = true;
        }
    }

    #[tokio::test]
    async fn handler_error_still_runs_on_stream_ended() {
        let chunks: Vec<Result<StreamChunk>> = vec![
            Ok(StreamChunk::Text("first".into())),
            Ok(StreamChunk::Text("second".into())),
            // Never reached: the handler errors on the second chunk above.
            Ok(StreamChunk::Text("third".into())),
        ];
        let mut stream: ResponseStream = Box::pin(futures::stream::iter(chunks));
        let (_, mut progress_rx) = mpsc::unbounded_channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let mut handler = ErroringHandler {
            started: false,
            ended: false,
            chunk_count: 0,
        };
        let outcome =
            run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler).await;

        assert!(handler.started);
        assert!(
            handler.ended,
            "on_stream_ended must run even when the handler errors"
        );
        assert!(outcome.is_err(), "the handler's error must propagate");
    }
    // -------------------------------------------------------------------
    // Loop contract (AGE-191 / AGE-192)
    //
    // Both frontends now drive this loop, so its callback sequence is the
    // shared half of the behaviour their own goldens pin. Recorded here, in
    // chatty-core, with no frontend crate in the dependency graph.
    // -------------------------------------------------------------------

    /// Records the loop's calls, not a frontend's interpretation of them.
    struct RecordingHandler {
        calls: Vec<String>,
    }

    fn label(chunk: &StreamChunk) -> &'static str {
        match chunk {
            StreamChunk::Text(_) => "Text",
            StreamChunk::Reasoning(_) => "Reasoning",
            StreamChunk::ToolCallDelta => "ToolCallDelta",
            StreamChunk::ToolCallStarted { .. } => "ToolCallStarted",
            StreamChunk::ToolCallInput { .. } => "ToolCallInput",
            StreamChunk::ToolCallResult { .. } => "ToolCallResult",
            StreamChunk::ToolCallError { .. } => "ToolCallError",
            StreamChunk::ApprovalRequested { .. } => "ApprovalRequested",
            StreamChunk::ApprovalResolved { .. } => "ApprovalResolved",
            StreamChunk::ClarificationRequested { .. } => "ClarificationRequested",
            StreamChunk::ApiCallUsage(_) => "ApiCallUsage",
            StreamChunk::CompactionUsage(_) => "CompactionUsage",
            StreamChunk::PluginUsage { .. } => "PluginUsage",
            StreamChunk::TurnUsage(_) => "TokenUsage",
            StreamChunk::TurnMessages(_) => "TurnMessages",
            StreamChunk::SteerDelivered(_) => "SteerDelivered",
            StreamChunk::Done => "Done",
            StreamChunk::Error(_) => "Error",
        }
    }

    impl StreamChunkHandler for RecordingHandler {
        fn on_stream_started(&mut self) {
            self.calls.push("on_stream_started".to_string());
        }

        fn on_chunk(&mut self, chunk: Result<StreamChunk>) -> Result<ChunkAction> {
            match chunk {
                Ok(chunk) => {
                    let name = label(&chunk);
                    // Terminate on the same chunks both frontends terminate on,
                    // so the recorded sequence reflects a real turn.
                    let action = if matches!(chunk, StreamChunk::Done | StreamChunk::Error(_)) {
                        ChunkAction::Break
                    } else {
                        ChunkAction::Continue
                    };
                    self.calls.push(format!(
                        "on_chunk(Ok({name})) -> {}",
                        match action {
                            ChunkAction::Break => "Break",
                            ChunkAction::Continue => "Continue",
                        }
                    ));
                    Ok(action)
                }
                Err(e) => {
                    self.calls
                        .push(format!("on_chunk(Err({:?})) -> Break", e.to_string()));
                    Ok(ChunkAction::Break)
                }
            }
        }

        fn on_progress(&mut self, progress: InvokeAgentProgress) {
            let name = match progress {
                InvokeAgentProgress::Started { .. } => "Started",
                InvokeAgentProgress::Text(_) => "Text",
                InvokeAgentProgress::Step(_) => "Step",
                InvokeAgentProgress::Finished { .. } => "Finished",
                InvokeAgentProgress::Swarm(_) => "Swarm",
                InvokeAgentProgress::Admitted(_) => "Admitted",
                InvokeAgentProgress::Waiting { .. } => "Waiting",
                InvokeAgentProgress::Resumed { .. } => "Resumed",
                InvokeAgentProgress::Conversation(_) => "Conversation",
                InvokeAgentProgress::Call(_) => "Call",
                InvokeAgentProgress::Heartbeat => "Heartbeat",
            };
            self.calls.push(format!("on_progress({name})"));
        }

        fn on_cancelled(&mut self) {
            self.calls.push("on_cancelled".to_string());
        }

        fn on_stream_ended(&mut self) {
            self.calls.push("on_stream_ended".to_string());
        }
    }

    async fn record_loop(scenario: crate::services::stream_fixtures::Scenario) -> Vec<String> {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        for progress in scenario.progress {
            progress_tx.send(progress).expect("receiver is alive");
        }
        drop(progress_tx);

        let mut stream =
            crate::services::stream_fixtures::scripted_stream(scenario.items, cancel_flag.clone());
        let mut handler = RecordingHandler { calls: Vec::new() };

        let outcome =
            run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler).await;
        handler.calls.push(match outcome {
            Ok(()) => "=> loop returned Ok".to_string(),
            Err(e) => format!("=> loop returned Err({:?})", e.to_string()),
        });
        handler.calls
    }

    #[tokio::test]
    async fn loop_callback_sequence_matches_goldens() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/services/goldens/stream_loop");
        for scenario in crate::services::stream_fixtures::scenarios()
            .into_iter()
            .chain([crate::services::stream_fixtures::clarification_scenario()])
        {
            let name = scenario.name;
            let calls = record_loop(scenario).await;
            crate::services::stream_fixtures::assert_golden(&dir, name, &calls);
        }
    }

    /// The loop reads the stream until it is told to stop, so a sub-agent that
    /// finished as the turn ended still has events queued. They used to be
    /// dropped, leaving the desktop's progress row on a stale line.
    #[tokio::test]
    async fn trailing_progress_is_drained_before_the_stream_ends() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();

        let chunks: Vec<Result<StreamChunk>> = vec![Ok(StreamChunk::Done)];
        let mut stream: ResponseStream = Box::pin(futures::stream::iter(chunks));

        // Queued but never reached by the loop: Done breaks on the first chunk.
        progress_tx
            .send(InvokeAgentProgress::Finished {
                success: true,
                result: Some("done".into()),
                usage: Vec::new(),
            })
            .expect("receiver is alive");

        let mut handler = RecordingHandler { calls: Vec::new() };
        // Break on Done before the biased progress branch can run.
        handler
            .on_chunk(Ok(StreamChunk::Done))
            .expect("handler does not fail");
        handler.calls.clear();

        run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler)
            .await
            .expect("loop completes");

        let ended = handler
            .calls
            .iter()
            .position(|c| c == "on_stream_ended")
            .expect("the loop ends the stream");
        let drained = handler
            .calls
            .iter()
            .position(|c| c == "on_progress(Finished)")
            .expect("the queued progress event is drained, not dropped");
        assert!(
            drained < ended,
            "progress must be drained before the turn ends, got {:?}",
            handler.calls
        );
    }

    // -------------------------------------------------------------------
    // Recovery policy (AGE-244 / D5): every kind x surface combination.
    // -------------------------------------------------------------------

    const ALL_KINDS: [StreamErrorKind; 11] = [
        StreamErrorKind::Auth,
        StreamErrorKind::RateLimited,
        StreamErrorKind::ProviderStatus(503),
        StreamErrorKind::Transport,
        StreamErrorKind::MalformedToolCall,
        StreamErrorKind::Stalled,
        StreamErrorKind::Cancelled,
        StreamErrorKind::UnknownToolCall,
        StreamErrorKind::EmptyCompletion,
        StreamErrorKind::BudgetExhausted,
        StreamErrorKind::Other,
    ];
    const ALL_SURFACES: [StreamSurface; 3] = [
        StreamSurface::Desktop,
        StreamSurface::InteractiveTui,
        StreamSurface::Headless,
    ];

    #[test]
    fn policy_covers_every_kind_and_surface_without_panicking() {
        for kind in ALL_KINDS {
            for surface in ALL_SURFACES {
                // Exhaustiveness is the point of this test: every combination
                // must return *some* decision, not panic on an unhandled arm.
                let _ = decide_recovery(kind, surface, 0);
            }
        }
    }

    #[test]
    fn auth_retries_once_then_stops() {
        for surface in ALL_SURFACES {
            assert!(matches!(
                decide_recovery(StreamErrorKind::Auth, surface, 0),
                RecoveryAction::Retry { .. }
            ));
            assert_eq!(
                decide_recovery(StreamErrorKind::Auth, surface, 1),
                RecoveryAction::Stop
            );
        }
    }

    /// AGE-2178: a 4xx refusal is the same request every time, so no
    /// surface retries it, headless included; a 5xx, and the transient
    /// 408/409/425, still retry there.
    #[test]
    fn a_client_error_status_is_never_retried() {
        for code in [400, 404, 413, 422, 499] {
            for surface in ALL_SURFACES {
                assert_eq!(
                    decide_recovery(StreamErrorKind::ProviderStatus(code), surface, 0),
                    RecoveryAction::Stop,
                    "{code} on {surface:?}"
                );
            }
        }
        for code in [408, 409, 425, 500] {
            assert!(
                matches!(
                    decide_recovery(
                        StreamErrorKind::ProviderStatus(code),
                        StreamSurface::Headless,
                        0
                    ),
                    RecoveryAction::Retry { .. }
                ),
                "{code}"
            );
        }
    }

    #[test]
    fn transport_class_retries_only_on_headless() {
        for kind in [
            StreamErrorKind::RateLimited,
            StreamErrorKind::ProviderStatus(500),
            StreamErrorKind::Transport,
        ] {
            assert_eq!(
                decide_recovery(kind, StreamSurface::Desktop, 0),
                RecoveryAction::Stop
            );
            assert_eq!(
                decide_recovery(kind, StreamSurface::InteractiveTui, 0),
                RecoveryAction::Stop
            );
            assert!(matches!(
                decide_recovery(kind, StreamSurface::Headless, 0),
                RecoveryAction::Retry { .. }
            ));
        }
    }

    #[test]
    fn headless_transport_retry_stops_after_its_budget() {
        let last_retry = HEADLESS_TRANSPORT_RETRY_ATTEMPTS - 1;
        assert!(matches!(
            decide_recovery(
                StreamErrorKind::Transport,
                StreamSurface::Headless,
                last_retry
            ),
            RecoveryAction::Retry { .. }
        ));
        assert_eq!(
            decide_recovery(
                StreamErrorKind::Transport,
                StreamSurface::Headless,
                HEADLESS_TRANSPORT_RETRY_ATTEMPTS
            ),
            RecoveryAction::Stop
        );
    }

    #[test]
    fn malformed_tool_call_nudges_once_on_interactive_surfaces() {
        for kind in [
            StreamErrorKind::MalformedToolCall,
            StreamErrorKind::UnknownToolCall,
        ] {
            for surface in [StreamSurface::Desktop, StreamSurface::InteractiveTui] {
                assert_eq!(decide_recovery(kind, surface, 0), RecoveryAction::Nudge);
                assert_eq!(decide_recovery(kind, surface, 1), RecoveryAction::Stop);
            }
        }
    }

    #[test]
    fn malformed_tool_call_uses_the_smaller_headless_budget() {
        let last_retry = HEADLESS_MALFORMED_JSON_RETRY_ATTEMPTS - 1;
        for kind in [
            StreamErrorKind::MalformedToolCall,
            StreamErrorKind::UnknownToolCall,
        ] {
            assert_eq!(
                decide_recovery(kind, StreamSurface::Headless, last_retry),
                RecoveryAction::Nudge
            );
            assert_eq!(
                decide_recovery(
                    kind,
                    StreamSurface::Headless,
                    HEADLESS_MALFORMED_JSON_RETRY_ATTEMPTS
                ),
                RecoveryAction::Stop
            );
        }
    }

    /// A stall resumes the turn only where nobody is there to type
    /// "continue", and only a bounded number of times.
    #[test]
    fn stall_resumes_only_on_headless_and_only_within_its_budget() {
        for surface in [StreamSurface::Desktop, StreamSurface::InteractiveTui] {
            assert_eq!(
                decide_recovery(StreamErrorKind::Stalled, surface, 0),
                RecoveryAction::Stop
            );
        }
        for attempt in 0..HEADLESS_STALL_RESUME_ATTEMPTS {
            assert_eq!(
                decide_recovery(StreamErrorKind::Stalled, StreamSurface::Headless, attempt),
                RecoveryAction::Retry {
                    after: std::time::Duration::ZERO
                }
            );
        }
        assert_eq!(
            decide_recovery(
                StreamErrorKind::Stalled,
                StreamSurface::Headless,
                HEADLESS_STALL_RESUME_ATTEMPTS
            ),
            RecoveryAction::Stop
        );
    }

    /// AGE-497: an unknown-tool call used to fall into `Other` (always
    /// `Stop`), ending the run outright on a one-token tool-name mistake.
    #[test]
    fn unknown_tool_call_is_not_lumped_into_other() {
        assert_ne!(
            decide_recovery(StreamErrorKind::UnknownToolCall, StreamSurface::Headless, 0),
            decide_recovery(StreamErrorKind::Other, StreamSurface::Headless, 0)
        );
    }

    #[test]
    fn cancelled_empty_and_other_always_stop() {
        for kind in [
            StreamErrorKind::Cancelled,
            StreamErrorKind::EmptyCompletion,
            StreamErrorKind::Other,
        ] {
            for surface in ALL_SURFACES {
                assert_eq!(decide_recovery(kind, surface, 0), RecoveryAction::Stop);
            }
        }
    }
}
