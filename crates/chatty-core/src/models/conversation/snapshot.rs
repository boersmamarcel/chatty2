use super::*;

// ── Snapshot → ConversationData ──────────────────────────────────────────────

/// Everything [`ConversationData`] is built from, owned and detached from the
/// live [`Conversation`].
///
/// This exists so the projection lives in one place. Before it, chatty-gpui
/// assembled `ConversationData` two different ways in two files and
/// chatty-server a third; a field added to `ConversationData` was silently
/// dropped by whichever copy the author did not open (AGE-293).
#[derive(Clone, Debug)]
pub struct ConversationSnapshot {
    pub id: String,
    pub title: String,
    pub model_id: String,
    pub entries: Vec<MessageEntry>,
    pub token_usage: ConversationTokenUsage,
    pub tool_call_count: u32,
    pub context_tokens: u32,
    pub regeneration_records: Vec<RegenerationRecord>,
    pub created_at: SystemTime,
    pub working_dir: Option<PathBuf>,
    pub agent_task_snapshot: Option<AgentTaskSnapshot>,
    pub sync: ConversationSync,
}

impl ConversationSnapshot {
    /// Serialize into the repository's row shape.
    ///
    /// Pure CPU over owned data: safe to call from a background task.
    /// `updated_at` is stamped here, at the moment the row is built.
    pub fn to_data(&self) -> Result<ConversationData> {
        let columns = self.sync.to_columns();
        Ok(ConversationData {
            id: self.id.clone(),
            title: self.title.clone(),
            model_id: self.model_id.clone(),
            message_history: serialize_history_of(&self.entries)?,
            system_traces: serialize_traces_of(&self.entries)?,
            token_usage: serde_json::to_string(&self.token_usage)
                .context("Failed to serialize token usage")?,
            attachment_paths: serialize_attachment_paths_of(&self.entries)?,
            message_timestamps: serialize_message_timestamps_of(&self.entries)?,
            message_feedback: serialize_message_feedback_of(&self.entries)?,
            regeneration_records: serde_json::to_string(&self.regeneration_records)
                .context("Failed to serialize regeneration records")?,
            created_at: unix_seconds(self.created_at),
            updated_at: unix_seconds(SystemTime::now()),
            working_dir: self
                .working_dir
                .as_ref()
                .map(|dir| dir.to_string_lossy().into_owned()),
            agent_task_snapshot: self
                .agent_task_snapshot
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .context("Failed to serialize agent task snapshot")?,
            // Local-only is all `NULL`, so a conversation that never syncs
            // keeps the bytes it had before sync existed.
            sync: columns.sync,
            placement: columns.placement,
            remote_version: columns.remote_version,
            last_synced_at: columns.last_synced_at,
            tool_call_count: self.tool_call_count,
            context_tokens: self.context_tokens,
        })
    }
}

/// Remove `items[index]` unless the array is shorter (old rows can carry
/// empty arrays).
fn remove_if_present<T>(items: &mut Vec<T>, index: usize) {
    if index < items.len() {
        items.remove(index);
    }
}

/// The per-message entries a repository row describes: the history zipped
/// with its traces, attachments, timestamps and feedback. The metadata arrays
/// fall back to empty when they do not parse, as rows from before they
/// existed carry none.
pub(super) fn entries_of(data: &ConversationData) -> Result<Vec<MessageEntry>> {
    // Deserialize message history
    let (history, removed) = history_compat::parse_history_with_removed(&data.message_history)
        .context("Failed to deserialize message history")?;

    // Deserialize system traces
    let system_traces = Conversation::deserialize_traces(&data.system_traces)
        .context("Failed to deserialize system traces")?;

    let non_null_traces = system_traces.iter().filter(|t| t.is_some()).count();
    tracing::debug!(
        conv_id = %data.id,
        total_traces = system_traces.len(),
        non_null_traces,
        history_len = history.len(),
        "Deserialized traces in from_data"
    );

    // Deserialize per-message metadata (with fallbacks for older data)
    let mut attachment_paths =
        Conversation::deserialize_attachment_paths(&data.attachment_paths).unwrap_or_default();
    let mut message_timestamps =
        Conversation::deserialize_message_timestamps(&data.message_timestamps).unwrap_or_default();
    let mut message_feedback =
        Conversation::deserialize_message_feedback(&data.message_feedback).unwrap_or_default();

    // The upgrade removed messages from the history; shorten the metadata the
    // same way so each survivor keeps its own (indices are into the original).
    let mut system_traces = system_traces;
    for &index in removed.iter().rev() {
        remove_if_present(&mut system_traces, index);
        remove_if_present(&mut attachment_paths, index);
        remove_if_present(&mut message_timestamps, index);
        remove_if_present(&mut message_feedback, index);
    }

    // Zip the deserialized arrays into MessageEntry structs
    let entries: Vec<MessageEntry> = history
        .into_iter()
        .enumerate()
        .map(|(i, message)| MessageEntry {
            message,
            system_trace: system_traces.get(i).cloned().flatten(),
            attachment_paths: attachment_paths.get(i).cloned().unwrap_or_default(),
            timestamp: message_timestamps.get(i).copied().flatten(),
            feedback: message_feedback.get(i).cloned().flatten(),
        })
        .collect();
    Ok(entries)
}

pub(super) fn unix_seconds(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

// The per-field projections, shared by `Conversation`'s `serialize_*` methods
// and by `ConversationSnapshot::to_data` so there is exactly one of each.

pub(super) fn serialize_history_of(entries: &[MessageEntry]) -> Result<String> {
    let messages: Vec<&Message> = entries.iter().map(|e| &e.message).collect();
    serde_json::to_string(&messages).context("Failed to serialize message history")
}

pub(super) fn serialize_traces_of(entries: &[MessageEntry]) -> Result<String> {
    let traces: Vec<Option<&serde_json::Value>> =
        entries.iter().map(|e| e.system_trace.as_ref()).collect();
    serde_json::to_string(&traces).context("Failed to serialize system traces")
}

pub(super) fn serialize_attachment_paths_of(entries: &[MessageEntry]) -> Result<String> {
    let paths: Vec<&Vec<PathBuf>> = entries.iter().map(|e| &e.attachment_paths).collect();
    serde_json::to_string(&paths).context("Failed to serialize attachment paths")
}

pub(super) fn serialize_message_timestamps_of(entries: &[MessageEntry]) -> Result<String> {
    let timestamps: Vec<Option<i64>> = entries.iter().map(|e| e.timestamp).collect();
    serde_json::to_string(&timestamps).context("Failed to serialize message timestamps")
}

pub(super) fn serialize_message_feedback_of(entries: &[MessageEntry]) -> Result<String> {
    let feedback: Vec<Option<&MessageFeedback>> =
        entries.iter().map(|e| e.feedback.as_ref()).collect();
    serde_json::to_string(&feedback).context("Failed to serialize message feedback")
}
