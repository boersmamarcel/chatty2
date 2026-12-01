use chatty_core::models::Conversation;
use chatty_core::services::github_pr_service::PullRequestSummary;
use chatty_core::services::{EmbeddingService, McpService, MemoryService, StreamError};

/// Heavy services loaded in the background after the TUI is displayed.
/// Delivered via `AppEvent::ServicesReady` so the engine can patch itself.
pub struct DeferredServices {
    pub user_secrets: Vec<(String, String)>,
    pub mcp_service: Option<McpService>,
    pub memory_service: Option<MemoryService>,
    pub search_settings:
        Option<chatty_core::settings::models::search_settings::SearchSettingsModel>,
    pub embedding_service: Option<EmbeddingService>,
}

/// Unified event type for the TUI application.
/// All async tasks (streaming, settings loading) send events through a single channel.
/// The main loop drains events between frames.
pub enum AppEvent {
    // ── Stream events ────────────────────────────────────────────────────
    StreamStarted,
    TextChunk(String),
    ToolCallStarted {
        id: String,
        name: String,
    },
    ToolCallInput {
        id: String,
        arguments: String,
    },
    ToolCallResult {
        id: String,
        result: String,
    },
    ToolCallError {
        id: String,
        error: String,
    },
    ApprovalRequested {
        id: String,
        command: String,
        is_sandboxed: bool,
        /// Who asked, when this approval was relayed up a call chain
        /// (AGE-646): shown outside the command, never folded into it
        /// (AGE-751).
        asker: Option<chatty_core::models::execution_approval_store::ApprovalAsker>,
    },
    ApprovalResolved {
        id: String,
        approved: bool,
    },
    ClarificationRequested {
        id: String,
        questions: Vec<chatty_core::models::clarification_store::ClarifyingQuestion>,
    },
    /// Per-request usage for one provider call within the turn. Folded into
    /// `ChatEngine::last_turn_usage` once `TokenUsage` (the turn's aggregate)
    /// arrives, so the last call's prompt size can stand in for the actual
    /// current context fill (AGE-223).
    ApiCallUsage(chatty_core::models::token_usage::ApiCallUsage),
    /// The turn's usage, folded from its per-request records by the session
    /// (the last call's prompt size is the actual context fill, AGE-223).
    TokenUsage(chatty_core::models::token_usage::TokenUsage),
    /// What one of the agent's plugins spent through `llm::complete` this
    /// turn (PL-U2): a line of its own, named in `TokenUsage::plugin`.
    PluginUsage(chatty_core::models::token_usage::TokenUsage),
    /// rig's record of the turn's messages, persisted behind the final text
    /// when the stream completes (AGE-247).
    TurnMessages(Vec<rig_core::completion::Message>),
    /// A message the user sent mid-turn reached the model (AGE-2329).
    SteerDelivered(String),
    /// A background shell command started, was stopped or ended (AGE-2363).
    Background(chatty_core::services::shell_service::BackgroundEvent),
    StreamCompleted,
    StreamCancelled,
    StreamError(StreamError),
    AgentProtocolFollowUp(String),

    // ── Lifecycle events ─────────────────────────────────────────────────
    /// Background conversation initialization completed successfully.
    ConversationInitialized {
        conversation: Box<Conversation>,
        generation: u64,
    },
    /// Background conversation initialization failed.
    ConversationInitFailed(String),
    /// Deferred services (MCP, memory, embedding, etc.) finished loading.
    ServicesReady(Box<DeferredServices>),
    /// Git branch detection completed in background.
    GitBranchDetected(Option<String>),
    /// GitHub pull request lookup for the workspace branch completed.
    PullRequestDetected(Option<Box<PullRequestSummary>>),
    TitleGenerated(String),
    /// The conversation was created on, or pushed to, the Hive account after
    /// a turn (AGE-2096): the sync state to record.
    SyncUpdated(chatty_core::models::conversation::ConversationSync),
    DelegationProgress(String),
    /// A one-time notice for the transcript (the shell runs unsandboxed).
    Notice(String),
    DelegationFinished(String),
    /// A turn's sub-agent progress, typed: the session records it in the
    /// trace and the transcript renders it as a line (AGE-274).
    Delegation(chatty_core::tools::invoke_agent_tool::InvokeAgentProgress),
    /// A batch of what a run nested under a delegation did, tagged by the
    /// broker (TB-1).
    SwarmEvent(chatty_fabric::SwarmEvent),
    /// A frame from a cloud conversation's server that is not a session
    /// event: an approval or question its run waits on, one settled
    /// elsewhere, a connector to sign in to (HX-19).
    CloudFrame(chatty_core::session::HostedFrame),
    /// The cloud turn this client was following is over (HX-19).
    CloudAttachEnded(chatty_core::session::AttachOutcome),
    /// The server's copy of the open cloud conversation, or the notice to
    /// show when it could not be read (HX-19).
    CloudDetail(Box<Result<chatty_core::services::hive_sync::ConversationDetail, String>>),
}

impl std::fmt::Debug for AppEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StreamStarted => write!(f, "StreamStarted"),
            Self::TextChunk(s) => f.debug_tuple("TextChunk").field(s).finish(),
            Self::ToolCallStarted { id, name } => f
                .debug_struct("ToolCallStarted")
                .field("id", id)
                .field("name", name)
                .finish(),
            Self::ToolCallInput { id, arguments } => f
                .debug_struct("ToolCallInput")
                .field("id", id)
                .field("arguments", arguments)
                .finish(),
            Self::ToolCallResult { id, result } => f
                .debug_struct("ToolCallResult")
                .field("id", id)
                .field("result", result)
                .finish(),
            Self::ToolCallError { id, error } => f
                .debug_struct("ToolCallError")
                .field("id", id)
                .field("error", error)
                .finish(),
            Self::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                asker,
            } => f
                .debug_struct("ApprovalRequested")
                .field("id", id)
                .field("command", command)
                .field("is_sandboxed", is_sandboxed)
                .field("asker", asker)
                .finish(),
            Self::ApprovalResolved { id, approved } => f
                .debug_struct("ApprovalResolved")
                .field("id", id)
                .field("approved", approved)
                .finish(),
            Self::ClarificationRequested { id, questions } => f
                .debug_struct("ClarificationRequested")
                .field("id", id)
                .field("questions", &questions.len())
                .finish(),
            Self::ApiCallUsage(call) => f.debug_tuple("ApiCallUsage").field(call).finish(),
            Self::TokenUsage(usage) => f.debug_tuple("TokenUsage").field(usage).finish(),
            Self::PluginUsage(usage) => f.debug_tuple("PluginUsage").field(usage).finish(),
            Self::TurnMessages(messages) => f
                .debug_tuple("TurnMessages")
                .field(&messages.len())
                .finish(),
            Self::SteerDelivered(text) => f.debug_tuple("SteerDelivered").field(text).finish(),
            Self::Background(event) => f.debug_tuple("Background").field(event).finish(),
            Self::StreamCompleted => write!(f, "StreamCompleted"),
            Self::StreamCancelled => write!(f, "StreamCancelled"),
            Self::StreamError(s) => f.debug_tuple("StreamError").field(s).finish(),
            Self::AgentProtocolFollowUp(s) => {
                f.debug_tuple("AgentProtocolFollowUp").field(s).finish()
            }
            Self::ConversationInitialized { generation, .. } => f
                .debug_struct("ConversationInitialized")
                .field("generation", generation)
                .finish_non_exhaustive(),
            Self::ConversationInitFailed(s) => {
                f.debug_tuple("ConversationInitFailed").field(s).finish()
            }
            Self::ServicesReady(_) => write!(f, "ServicesReady"),
            Self::GitBranchDetected(b) => f.debug_tuple("GitBranchDetected").field(b).finish(),
            Self::PullRequestDetected(pr) => {
                f.debug_tuple("PullRequestDetected").field(pr).finish()
            }
            Self::TitleGenerated(s) => f.debug_tuple("TitleGenerated").field(s).finish(),
            Self::SyncUpdated(sync) => f.debug_tuple("SyncUpdated").field(sync).finish(),
            Self::Notice(s) => f.debug_tuple("Notice").field(s).finish(),
            Self::DelegationProgress(s) => f.debug_tuple("DelegationProgress").field(s).finish(),
            Self::DelegationFinished(s) => f.debug_tuple("DelegationFinished").field(s).finish(),
            Self::Delegation(p) => f.debug_tuple("Delegation").field(p).finish(),
            Self::SwarmEvent(e) => f.debug_tuple("SwarmEvent").field(e).finish(),
            Self::CloudFrame(frame) => f.debug_tuple("CloudFrame").field(frame).finish(),
            Self::CloudAttachEnded(outcome) => {
                f.debug_tuple("CloudAttachEnded").field(outcome).finish()
            }
            Self::CloudDetail(result) => f
                .debug_tuple("CloudDetail")
                .field(&result.as_ref().as_ref().map(|detail| &detail.id))
                .finish(),
        }
    }
}

/// The TUI's binding to chatty-core's turn contract (AGE-194): every
/// [`SessionEvent`](chatty_core::session::SessionEvent) maps onto exactly
/// one stream `AppEvent`, so the engine's event handling is unchanged by
/// where the turn runs.
///
/// One deliberate reconciliation with the pre-session TUI: a transport
/// failure mid-stream arrives as `StreamError` *before* `StreamCompleted`,
/// rather than as an `Err` the spawning task turned into a `StreamError`
/// *after* it. The sequence is the desktop's, and the one a frontend can act
/// on in order.
impl From<chatty_core::session::SessionEvent> for AppEvent {
    fn from(event: chatty_core::session::SessionEvent) -> Self {
        use chatty_core::session::SessionEvent;

        match event {
            SessionEvent::TurnStarted => AppEvent::StreamStarted,
            SessionEvent::Text(text) => AppEvent::TextChunk(text),
            SessionEvent::ToolCallStarted { id, name } => AppEvent::ToolCallStarted { id, name },
            SessionEvent::ToolCallInput { id, arguments } => {
                AppEvent::ToolCallInput { id, arguments }
            }
            SessionEvent::ToolCallResult { id, result } => AppEvent::ToolCallResult { id, result },
            SessionEvent::ToolCallError { id, error } => AppEvent::ToolCallError { id, error },
            SessionEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                detail,
            } => AppEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                asker: detail.asker,
            },
            SessionEvent::ApprovalResolved { id, approved } => {
                AppEvent::ApprovalResolved { id, approved }
            }
            SessionEvent::ClarificationRequested { id, questions } => {
                AppEvent::ClarificationRequested { id, questions }
            }
            SessionEvent::ApiCallUsage(call) => AppEvent::ApiCallUsage(call),
            SessionEvent::TokenUsage(usage) => AppEvent::TokenUsage(usage),
            SessionEvent::PluginUsage(usage) => AppEvent::PluginUsage(usage),
            SessionEvent::TurnMessages(messages) => AppEvent::TurnMessages(messages),
            SessionEvent::SteerDelivered(text) => AppEvent::SteerDelivered(text),
            SessionEvent::Delegation(progress) => AppEvent::Delegation(progress),
            SessionEvent::SwarmEvent(event) => AppEvent::SwarmEvent(event),
            SessionEvent::Error(error) => AppEvent::StreamError(error),
            SessionEvent::Cancelled => AppEvent::StreamCancelled,
            SessionEvent::TurnEnded => AppEvent::StreamCompleted,
            SessionEvent::FollowUp(prompt) => AppEvent::AgentProtocolFollowUp(prompt),
        }
    }
}
