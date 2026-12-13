use super::*;

impl Conversation {
    // ── Serialization (backward-compatible with ConversationData format) ─────

    /// Deserialize message history from JSON string.
    ///
    /// Accepts the legacy untagged assistant content block an older rig wrote
    /// (AGE-369); see [`history_compat`](crate::models::history_compat).
    pub fn deserialize_history(json: &str) -> Result<Vec<Message>> {
        history_compat::parse_history(json).context("Failed to deserialize message history")
    }

    /// Deserialize system traces from JSON string
    pub fn deserialize_traces(json: &str) -> Result<Vec<Option<serde_json::Value>>> {
        serde_json::from_str(json).context("Failed to deserialize system traces")
    }

    /// Deserialize attachment paths from JSON string
    pub fn deserialize_attachment_paths(json: &str) -> Result<Vec<Vec<PathBuf>>> {
        serde_json::from_str(json).context("Failed to deserialize attachment paths")
    }

    /// Deserialize message timestamps from JSON string
    pub fn deserialize_message_timestamps(json: &str) -> Result<Vec<Option<i64>>> {
        serde_json::from_str(json).context("Failed to deserialize message timestamps")
    }

    /// Set feedback for a specific message by index
    pub fn set_message_feedback(&mut self, index: usize, feedback: Option<MessageFeedback>) {
        if let Some(entry) = self.entries.get_mut(index) {
            entry.feedback = feedback;
            self.updated_at = SystemTime::now();
        }
    }

    /// Append a trace item to the activity trail of the most recent
    /// assistant message, once that message has settled (AGE-156: browser
    /// control handoffs happen between turns, after the streaming trace is
    /// gone). Returns `false` when there is no assistant message to attach
    /// it to.
    pub fn append_trace_item_to_last_assistant(&mut self, item: TraceItem) -> bool {
        let appended = append_trace_item_state(&mut self.entries, item);
        if appended {
            self.updated_at = SystemTime::now();
        }
        appended
    }

    /// Deserialize message feedback from JSON string
    pub fn deserialize_message_feedback(json: &str) -> Result<Vec<Option<MessageFeedback>>> {
        serde_json::from_str(json).context("Failed to deserialize message feedback")
    }

    /// Deserialize the persisted agent task snapshot from JSON.
    pub fn deserialize_agent_task_snapshot(json: &str) -> Result<AgentTaskSnapshot> {
        serde_json::from_str(json).context("Failed to deserialize agent task snapshot")
    }

    /// Whether this conversation is synced, and where its turns run.
    pub fn sync(&self) -> &ConversationSync {
        &self.sync
    }

    /// Record a new sync state: a move between this device and the cloud, or
    /// a pull that brought this copy in line with the server.
    ///
    /// The caller owns the transfer of history; this only records the
    /// outcome, and is the last step of a move so a failed transfer leaves
    /// the conversation exactly as it was.
    pub fn set_sync(&mut self, sync: ConversationSync) {
        self.sync = sync;
        self.updated_at = SystemTime::now();
    }

    /// Get regeneration records for this conversation
    pub fn regeneration_records(&self) -> &[RegenerationRecord] {
        &self.regeneration_records
    }

    /// Record a regeneration event, capturing the original assistant response text
    /// before it is replaced. This creates a DPO preference pair where the original
    /// text is the "rejected" response and the new response (after regeneration) is "chosen".
    pub fn record_regeneration(
        &mut self,
        message_index: usize,
        original_text: String,
        original_timestamp: i64,
    ) {
        let now = unix_seconds(SystemTime::now());

        self.regeneration_records.push(RegenerationRecord {
            message_index,
            original_text,
            original_timestamp,
            regeneration_timestamp: now,
        });
        self.updated_at = SystemTime::now();
    }

    /// Deserialize regeneration records from JSON string
    pub fn deserialize_regeneration_records(json: &str) -> Result<Vec<RegenerationRecord>> {
        serde_json::from_str(json).context("Failed to deserialize regeneration records")
    }

    /// A cheap owned copy of everything [`ConversationData`] is built from.
    ///
    /// Clones entries and metadata; runs no serde. Take this on the thread
    /// that owns the conversation, then call
    /// [`ConversationSnapshot::to_data`] wherever the CPU is cheaper — which
    /// is what the desktop does to keep `serde_json` off the UI thread
    /// (AGE-220, finding F3).
    pub fn snapshot(&self) -> ConversationSnapshot {
        ConversationSnapshot {
            id: self.id.clone(),
            title: self.title.clone(),
            model_id: self.model_id.clone(),
            entries: self.entries.clone(),
            token_usage: self.token_usage.clone(),
            tool_call_count: self.tool_call_count,
            context_tokens: self.context_tokens,
            regeneration_records: self.regeneration_records.clone(),
            created_at: self.created_at,
            working_dir: self.working_dir.clone(),
            agent_task_snapshot: self.agent_task_snapshot.clone(),
            sync: self.sync.clone(),
        }
    }

    /// Serialize straight into the repository's row shape.
    ///
    /// Convenience for callers that are not on a latency-sensitive thread;
    /// [`snapshot`](Self::snapshot) plus
    /// [`to_data`](ConversationSnapshot::to_data) is the two-phase form.
    pub fn to_conversation_data(&self) -> Result<ConversationData> {
        self.snapshot().to_data()
    }

    /// Remove the last assistant message and its metadata, together with the
    /// tool round-trips of its turn (AGE-247), back to the user text message
    /// that started it.
    /// Returns the (text, timestamp) of the removed message if found, or None.
    /// Used during regeneration to replace the old response.
    pub fn remove_last_assistant_message(&mut self) -> Option<(String, Option<i64>)> {
        let removed = remove_last_turn_state(&mut self.entries)?;
        self.updated_at = SystemTime::now();
        Some(removed)
    }

    /// Replace the conversation history with a summarized version.
    ///
    /// `new_history` is the output of `summarize_oldest_half()`: a single summary
    /// message followed by the tail of the original history starting at
    /// `original_tail_offset`. Metadata from the preserved tail is carried over;
    /// the summary message at index 0 gets default/empty metadata.
    pub fn replace_history(&mut self, new_history: Vec<Message>, original_tail_offset: usize) {
        let tail_start = original_tail_offset.min(self.entries.len());

        let mut new_entries = Vec::with_capacity(new_history.len());

        // Summary message at index 0 with default metadata
        if let Some(summary_msg) = new_history.first() {
            new_entries.push(MessageEntry {
                message: summary_msg.clone(),
                system_trace: None,
                attachment_paths: vec![],
                timestamp: None,
                feedback: None,
            });
        }

        // Preserve metadata from the kept tail of the original history
        for (msg, old_entry) in new_history
            .into_iter()
            .skip(1)
            .zip(self.entries[tail_start..].iter())
        {
            new_entries.push(MessageEntry {
                message: msg,
                system_trace: old_entry.system_trace.clone(),
                attachment_paths: old_entry.attachment_paths.clone(),
                timestamp: old_entry.timestamp,
                feedback: old_entry.feedback.clone(),
            });
        }

        self.entries = new_entries;
        self.updated_at = SystemTime::now();
    }

    /// Adopt a history that came from somewhere else (AGE-298).
    ///
    /// Both directions of a local↔hosted move end here: `chatty-server`
    /// importing a conversation the user took online, and this end rebuilding
    /// one it brought back. The messages are the whole payload — traces,
    /// attachments and feedback are per-message metadata that the wire does
    /// not carry, so they start empty rather than being invented, which is
    /// what AGE-298's table means by saying attachments do not move.
    ///
    /// Distinct from [`replace_history`](Self::replace_history), which is
    /// summarization: that one treats index 0 as a generated summary and
    /// carries the surviving tail's metadata across. Importing has no tail to
    /// carry and no summary to special-case, and conflating the two would put
    /// the first imported message's metadata on the wrong row.
    pub fn import_history(&mut self, messages: Vec<Message>) {
        self.entries = messages
            .into_iter()
            .map(|message| MessageEntry {
                message,
                system_trace: None,
                attachment_paths: Vec::new(),
                timestamp: None,
                feedback: None,
            })
            .collect();
        self.updated_at = SystemTime::now();
    }

    /// Adopt the server's copy of a synced conversation (AGE-2088).
    ///
    /// The server is canonical for a synced conversation (plan D3), so its
    /// history, usage and totals replace this device's. Unlike
    /// [`import_history`](Self::import_history), which starts every message's
    /// metadata empty, the server's traces and timestamps are kept.
    ///
    /// Where the message at an index is the same one this device holds, its
    /// trace, timestamp and feedback stay this device's when it has them: the
    /// server sends only a projection of a trace (AGE-2157), and the full one
    /// this device recorded is the richer copy of the same turn. The server's
    /// fill the messages this device has none for. Metadata never lands on a
    /// different message. Usage the server did not send is kept, and so is
    /// usage that holds delegated-agent or plugin lines, which the server's
    /// projection cannot carry. The creation time stays this device's when
    /// `data` has none (`created_at` 0).
    ///
    /// Attachment paths never come from `data` (AGE-2143): a path the server
    /// names is not a file on this device, and must never become one this
    /// device reads or uploads. A message keeps this device's attachments
    /// only where it is the same message.
    ///
    /// What stays this device's own: the local id, the bound model and agent,
    /// the working directory, and the sync state, which the caller sets once
    /// it knows what version it adopted.
    pub fn replace_from_remote(&mut self, data: ConversationData) -> Result<()> {
        let mut entries = entries_of(&data)?;
        for entry in &mut entries {
            entry.attachment_paths = Vec::new();
        }
        for (entry, local) in entries.iter_mut().zip(&self.entries) {
            if !same_message(&entry.message, &local.message) {
                continue;
            }
            entry.attachment_paths = local.attachment_paths.clone();
            if local.system_trace.is_some() {
                entry.system_trace = local.system_trace.clone();
            }
            if local.timestamp.is_some() {
                entry.timestamp = local.timestamp;
            }
            if local.feedback.is_some() {
                entry.feedback = local.feedback.clone();
            }
        }

        self.entries = entries;
        if !data.title.is_empty() {
            self.title = data.title;
        }
        // The server's usage is a projection of each turn's own lines;
        // delegated-agent and plugin lines are not in it (AGE-2157). A local
        // record holding any of those is the fuller one: it stays.
        let local_has_unprojected = self
            .token_usage
            .message_usages
            .iter()
            .any(|line| line.delegated_to.is_some() || line.plugin.is_some());
        if !local_has_unprojected
            && let Ok(usage) = Self::deserialize_token_usage(&data.token_usage)
            && !usage.message_usages.is_empty()
        {
            self.token_usage = usage;
        }
        if let Ok(records) = Self::deserialize_regeneration_records(&data.regeneration_records)
            && !records.is_empty()
        {
            self.regeneration_records = records;
        }
        if let Some(snapshot) = data
            .agent_task_snapshot
            .as_deref()
            .and_then(|json| Self::deserialize_agent_task_snapshot(json).ok())
        {
            self.agent_task_snapshot = Some(snapshot);
        }
        if data.tool_call_count > 0 {
            self.tool_call_count = data.tool_call_count;
        }
        if data.context_tokens > 0 {
            self.context_tokens = data.context_tokens;
        }
        if data.created_at > 0 {
            self.created_at = UNIX_EPOCH + Duration::from_secs(data.created_at as u64);
        }
        self.updated_at = if data.updated_at > 0 {
            UNIX_EPOCH + Duration::from_secs(data.updated_at as u64)
        } else {
            SystemTime::now()
        };
        Ok(())
    }

    /// How many messages automatic memory extraction has read (AGE-2547).
    pub fn memory_extract_mark(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.memory_extract_mark.clone()
    }

    /// Get the pending artifacts handle for this conversation's tools
    pub fn pending_artifacts(&self) -> PendingArtifacts {
        self.pending_artifacts.clone()
    }

    /// The type-erased agent (typed `agent()` is in `factories`).
    pub(crate) fn erased_agent(&self) -> ErasedArc {
        self.agent.clone()
    }

    /// The type-erased shell session (typed accessor is in `factories`).
    pub(crate) fn erased_shell_session(&self) -> Option<ErasedArc> {
        self.shell_session.clone()
    }

    /// The type-erased progress slot (typed accessor is in `factories`).
    pub(crate) fn erased_progress_slot(&self) -> ErasedArc {
        self.invoke_agent_progress_slot.clone()
    }

    pub(crate) fn replace_progress_slot(&mut self, slot: ErasedArc) {
        self.invoke_agent_progress_slot = slot;
    }

    /// Replace the type-erased shell session and stamp the update time.
    pub(crate) fn replace_shell_session(&mut self, session: Option<ErasedArc>) {
        self.shell_session = session;
        self.updated_at = SystemTime::now();
    }

    /// Get the per-conversation working directory override
    pub fn working_dir(&self) -> Option<&PathBuf> {
        self.working_dir.as_ref()
    }

    /// Get the effective workspace directory the current agent was built with
    pub fn agent_workspace_dir(&self) -> Option<&PathBuf> {
        self.agent_workspace_dir.as_ref()
    }

    /// Set or clear the per-conversation working directory override
    pub fn set_working_dir(&mut self, dir: Option<PathBuf>) {
        self.working_dir = dir;
        self.updated_at = SystemTime::now();
    }

    /// Get the latest persisted agent todo panel snapshot for this conversation.
    pub fn agent_task_snapshot(&self) -> Option<&AgentTaskSnapshot> {
        self.agent_task_snapshot.as_ref()
    }

    /// Set or clear the persisted agent todo panel snapshot for this conversation.
    pub fn set_agent_task_snapshot(&mut self, snapshot: Option<AgentTaskSnapshot>) {
        self.agent_task_snapshot = snapshot;
        self.updated_at = SystemTime::now();
    }

    /// Set the agent and model synchronously (for model switching without
    /// blocking). The model's prices come with it, so the next turn is
    /// costed at the new model's rates.
    pub(crate) fn replace_agent(
        &mut self,
        agent: ErasedArc,
        model_config: &ModelConfig,
        agent_workspace_dir: Option<PathBuf>,
    ) {
        self.agent = agent;
        self.model_id = model_config.id.clone();
        self.pricing = model_config.token_pricing();
        self.model_ref = model_config.model_ref();
        self.think_disabled = ollama_think(model_config) == Some(false);
        self.agent_workspace_dir = agent_workspace_dir;
        self.updated_at = SystemTime::now();
    }
}
