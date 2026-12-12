use super::*;

impl Conversation {
    /// Get token usage stats
    pub fn token_usage(&self) -> &ConversationTokenUsage {
        &self.token_usage
    }

    /// What a turn on the bound model is costed at, if it has prices.
    pub fn pricing(&self) -> Option<&TokenPricing> {
        self.pricing.as_ref()
    }

    /// The bound model: what a turn's own usage is spent on (AGE-682).
    pub fn model_ref(&self) -> &ModelRef {
        &self.model_ref
    }

    /// Whether the bound model's thinking channel is switched off
    /// (`extra_params.think` = `"false"`; AGE-404).
    pub fn think_disabled(&self) -> bool {
        self.think_disabled
    }

    /// Tool calls made over the conversation's lifetime (AGE-351).
    pub fn tool_call_count(&self) -> u32 {
        self.tool_call_count
    }

    /// Prompt size of the last completed API call: `input + cache_read +
    /// cache_write`, output excluded (AGE-351). 0 until a turn reports usage.
    pub fn context_tokens(&self) -> u32 {
        self.context_tokens
    }

    /// Count a turn's tool calls into the lifetime total (AGE-351).
    pub fn add_tool_calls(&mut self, count: u32) {
        self.tool_call_count = self.tool_call_count.saturating_add(count);
    }

    /// Add token usage for the most recent exchange. The exchange's last
    /// request is the one whose prompt is the current context fill; a record
    /// without per-request usage holds the provider's aggregate as its one
    /// stand-in, so its exchange prompt total is used the same way.
    pub fn add_token_usage(&mut self, usage: TokenUsage) {
        self.context_tokens = usage
            .last_call()
            .map(|call| call.prompt_tokens())
            .unwrap_or_else(|| usage.prompt_tokens());
        self.token_usage.add_usage(usage);
        self.updated_at = SystemTime::now();
    }

    /// Add what a delegated agent spent on this conversation's behalf
    /// (AGE-415): a line on the usage record and the totals, but not the
    /// context fill — that is the worker's prompt, not this agent's.
    pub fn add_delegated_usage(&mut self, usage: TokenUsage) {
        self.token_usage.add_usage(usage);
        self.updated_at = SystemTime::now();
    }

    /// Serialize token usage to JSON string
    pub fn serialize_token_usage(&self) -> Result<String> {
        serde_json::to_string(&self.token_usage).context("Failed to serialize token usage")
    }

    /// Deserialize token usage from JSON string
    pub fn deserialize_token_usage(json: &str) -> Result<ConversationTokenUsage> {
        let mut usage: ConversationTokenUsage =
            serde_json::from_str(json).context("Failed to deserialize token usage")?;
        usage.forget_unattributed_costs();
        Ok(usage)
    }

    /// Get the current streaming message content (if any)
    pub fn streaming_message(&self) -> Option<&String> {
        self.streaming_message.as_ref()
    }

    /// Set the streaming message content
    pub fn set_streaming_message(&mut self, content: Option<String>) {
        self.streaming_message = content;
    }

    /// Get the current streaming trace (if any)
    pub fn streaming_trace(&self) -> Option<&SystemTrace> {
        self.streaming_trace.as_ref()
    }

    /// Get a mutable reference to the current streaming trace (if any)
    pub fn streaming_trace_mut(&mut self) -> Option<&mut SystemTrace> {
        self.streaming_trace.as_mut()
    }

    /// Set the streaming trace
    pub fn set_streaming_trace(&mut self, trace: Option<SystemTrace>) {
        self.streaming_trace = trace;
    }

    /// The sub-agent progress traces of the turn in flight, in the order
    /// they opened, each with the call that made it.
    pub fn streaming_delegation_traces(&self) -> &[(u64, SystemTrace)] {
        &self.streaming_delegation_traces
    }

    pub fn clear_streaming_delegation_traces(&mut self) {
        self.streaming_delegation_traces.clear();
    }

    pub fn start_delegation_progress(&mut self, call: u64, prompt: &str, source: ToolSource) {
        start_delegation_progress_state(
            &mut self.streaming_delegation_traces,
            call,
            prompt,
            source,
        );
    }

    pub fn append_delegation_progress(&mut self, call: u64, line: &str) {
        append_delegation_progress_state(&mut self.streaming_delegation_traces, call, line);
    }

    pub fn finalize_delegation_progress(
        &mut self,
        call: u64,
        success: bool,
        result: Option<String>,
    ) {
        finalize_delegation_progress_state(
            &mut self.streaming_delegation_traces,
            call,
            success,
            result,
        );
    }

    /// Get or create the streaming trace, returning a mutable reference
    pub fn ensure_streaming_trace(&mut self) -> &mut SystemTrace {
        self.streaming_trace.get_or_insert_with(SystemTrace::new)
    }

    /// Append text to the streaming message
    pub fn append_streaming_content(&mut self, text: &str) {
        if let Some(ref mut content) = self.streaming_message {
            content.push_str(text);
        } else {
            let mut s = String::with_capacity(32_768);
            s.push_str(text);
            self.streaming_message = Some(s);
        }
    }
}
