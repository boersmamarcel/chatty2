use super::*;

impl Conversation {
    /// Build a new conversation around an already-built agent. The typed
    /// `Conversation::new` lives in `factories::conversation_agent`; the
    /// agent, shell session and progress slot are stored type-erased so this
    /// module names no factory, service or tool type (ADR-0122).
    pub(crate) fn new_with_agent(
        id: String,
        title: String,
        model_config: &ModelConfig,
        pending_artifacts: PendingArtifacts,
        agent_workspace_dir: Option<PathBuf>,
        built: ErasedAgent,
    ) -> Self {
        let now = SystemTime::now();
        Self {
            id,
            title,
            model_id: model_config.id.clone(),
            agent: built.agent,
            entries: Vec::new(),
            regeneration_records: Vec::new(),
            token_usage: ConversationTokenUsage::new(),
            tool_call_count: 0,
            context_tokens: 0,
            pricing: model_config.token_pricing(),
            model_ref: model_config.model_ref(),
            think_disabled: ollama_think(model_config) == Some(false),
            created_at: now,
            updated_at: now,
            streaming_message: None,
            streaming_trace: None,
            streaming_delegation_traces: Vec::new(),
            streaming_turn_messages: None,
            pending_artifacts,
            shell_session: built.shell_session,
            working_dir: None,
            agent_task_snapshot: None,
            agent_workspace_dir,
            invoke_agent_progress_slot: built.invoke_agent_progress_slot,
            memory_extract_mark: Arc::default(),
            sync: ConversationSync::LocalOnly,
        }
    }

    /// Restore a conversation from persisted data around an already-built
    /// agent. See [`Conversation::new_with_agent`].
    pub(crate) fn from_data_with_agent(
        data: ConversationData,
        model_config: &ModelConfig,
        pending_artifacts: PendingArtifacts,
        agent_workspace_dir: Option<PathBuf>,
        built: ErasedAgent,
    ) -> Result<Self> {
        let entries = entries_of(&data)?;

        // Deserialize regeneration records (with fallback to empty if not present)
        let regeneration_records =
            Self::deserialize_regeneration_records(&data.regeneration_records).unwrap_or_default();

        // Deserialize token usage (with fallback to empty if not present)
        let token_usage = Self::deserialize_token_usage(&data.token_usage)
            .unwrap_or_else(|_| ConversationTokenUsage::new());
        let agent_task_snapshot = data
            .agent_task_snapshot
            .as_deref()
            .and_then(|json| Self::deserialize_agent_task_snapshot(json).ok());
        let sync = ConversationSync::of_data(&data);

        // Convert Unix timestamps to SystemTime
        let created_at = UNIX_EPOCH + Duration::from_secs(data.created_at as u64);
        let updated_at = UNIX_EPOCH + Duration::from_secs(data.updated_at as u64);

        Ok(Self {
            id: data.id,
            title: data.title,
            model_id: data.model_id,
            agent: built.agent,
            entries,
            regeneration_records,
            token_usage,
            tool_call_count: data.tool_call_count,
            context_tokens: data.context_tokens,
            pricing: model_config.token_pricing(),
            model_ref: model_config.model_ref(),
            think_disabled: ollama_think(model_config) == Some(false),
            created_at,
            updated_at,
            streaming_message: None, // Always start fresh, streaming state is transient
            streaming_trace: None,
            streaming_delegation_traces: Vec::new(),
            streaming_turn_messages: None,
            pending_artifacts,
            shell_session: built.shell_session,
            working_dir: data.working_dir.map(PathBuf::from),
            agent_task_snapshot,
            agent_workspace_dir,
            invoke_agent_progress_slot: built.invoke_agent_progress_slot,
            memory_extract_mark: Arc::default(),
            sync,
        })
    }

    /// Add user message to history with attachment paths
    pub fn add_user_message_with_attachments(
        &mut self,
        message: Message,
        attachments: Vec<PathBuf>,
    ) {
        self.add_user_message_with_trace(message, attachments, None);
    }

    /// [`add_user_message_with_attachments`](Self::add_user_message_with_attachments)
    /// with the entry's `system_trace` set: a triggered turn's user entry
    /// carries its automation mark there (AGE-3407).
    pub fn add_user_message_with_trace(
        &mut self,
        message: Message,
        attachments: Vec<PathBuf>,
        system_trace: Option<serde_json::Value>,
    ) {
        let now = SystemTime::now();
        let timestamp = unix_seconds(now);
        self.entries.push(MessageEntry {
            message,
            system_trace,
            attachment_paths: attachments,
            timestamp: Some(timestamp),
            feedback: None,
        });
        self.updated_at = now;
    }

    /// Finalize response after stream is consumed.
    /// `attachments` contains paths to files generated by tool calls (e.g. plots)
    /// that should be displayed inline in the assistant message.
    /// `trace` is the system trace (tool calls, thinking blocks) for this response.
    ///
    /// When the stream delivered rig's record of the turn
    /// (`set_streaming_turn_messages`), its tool-call and tool-result messages
    /// are persisted first, in order, so the model sees its own tool activity
    /// on later turns (AGE-247). They carry no trace and no attachments; both
    /// stay on the final text entry, which the transcript renders from.
    pub fn finalize_response(
        &mut self,
        response_text: String,
        attachments: Vec<PathBuf>,
        trace: Option<serde_json::Value>,
    ) {
        let now = SystemTime::now();
        let timestamp = unix_seconds(now);
        finalize_response_state(
            &mut self.entries,
            self.streaming_turn_messages.take(),
            response_text,
            attachments,
            trace,
            timestamp,
        );
        self.updated_at = now;
    }

    /// Finalize a turn's response using the one shared empty-turn rule
    /// (AGE-243 / D4): persist when the response carries text or a trace,
    /// otherwise treat the turn as empty and roll back the pending user
    /// message that triggered it — a dangling unanswered user message would
    /// be rejected by the provider on the next request. Both frontends'
    /// finalizers (desktop's `finalize_completed_stream` /
    /// `finalize_stopped_stream`, TUI's `finalize_partial_response`) call
    /// this instead of each implementing their own drop-vs-persist rule.
    ///
    /// A persisted turn also persists rig's record of its tool round-trips
    /// ahead of the final text, when the stream delivered one
    /// (`set_streaming_turn_messages`, AGE-247). The record is taken on both
    /// outcomes, so a dropped turn discards it rather than leaking it into
    /// the next one.
    pub fn finalize_turn(
        &mut self,
        text: String,
        artifacts: Vec<PathBuf>,
        trace: Option<serde_json::Value>,
    ) -> TurnOutcome {
        let outcome = finalize_turn_state(
            &mut self.entries,
            self.streaming_turn_messages.take(),
            text,
            artifacts,
            trace,
        );
        self.updated_at = SystemTime::now();
        outcome
    }

    /// [`finalize_turn`](Self::finalize_turn) for a turn a stall or a
    /// connection failure ended (AGE-1438; see
    /// [`kept_failed_turn_note`](crate::models::stream_error_kind::kept_failed_turn_note)).
    /// Its round-trips are persisted as on any turn, and so is the user
    /// message of a turn that produced nothing, so a "continue" has the task
    /// and the work in context. A turn with no text of its own gets `note`
    /// as its reply, so the history still alternates and never ends on an
    /// empty assistant text, which some providers reject. `note` is a fixed
    /// sentence, never the error's own text: that can carry a provider's
    /// raw body or a request URL, and the history is saved, shown and sent
    /// back to the provider. Always `Persisted`, except when there is
    /// nothing at all to keep.
    pub fn finalize_failed_turn(
        &mut self,
        text: String,
        artifacts: Vec<PathBuf>,
        trace: Option<serde_json::Value>,
        note: &str,
    ) -> TurnOutcome {
        let outcome = finalize_failed_turn_state(
            &mut self.entries,
            self.streaming_turn_messages.take(),
            text,
            artifacts,
            trace,
            note,
        );
        self.updated_at = SystemTime::now();
        outcome
    }

    /// The last entry's text when it is the fixed note a kept failed turn was
    /// persisted with (AGE-1438), for a frontend whose live view has to
    /// show it: the stream never carried it.
    pub fn kept_failed_turn_note(&self) -> Option<String> {
        let entry = self.entries.last()?;
        let Message::Assistant(rig_core::message::AssistantMessage { content, .. }) =
            &entry.message
        else {
            return None;
        };
        let text: String = content
            .iter()
            .filter_map(|c| match c {
                AssistantContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        is_kept_failed_turn_note(&text).then_some(text)
    }

    /// Keep rig's record of the turn in flight until the turn is finalized.
    pub fn set_streaming_turn_messages(&mut self, messages: Option<Vec<Message>>) {
        self.streaming_turn_messages = messages;
    }

    /// Get conversation ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Get conversation title
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Set conversation title
    pub fn set_title(&mut self, title: String) {
        self.title = title;
        self.updated_at = SystemTime::now();
    }

    /// Get model ID
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// Get all message entries (messages with their metadata)
    pub fn entries(&self) -> &[MessageEntry] {
        &self.entries
    }

    /// Collect just the rig `Message`s (for LLM API calls).
    /// Callers that need messages alongside their metadata should use `entries()`.
    pub fn messages(&self) -> Vec<Message> {
        self.entries.iter().map(|e| e.message.clone()).collect()
    }

    /// Get creation timestamp
    pub fn created_at(&self) -> SystemTime {
        self.created_at
    }

    /// Get last update timestamp
    pub fn updated_at(&self) -> SystemTime {
        self.updated_at
    }

    /// Get the count of messages in history
    pub fn message_count(&self) -> usize {
        self.entries.len()
    }
}
