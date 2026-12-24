use super::*;

impl A2aClient {
    /// The process's client for a plain A2A call: built once and handed out
    /// as clones, which share its two HTTP clients and their connections
    /// (AGE-1882). Building one loads the system's root certificates twice.
    pub fn new() -> Self {
        static SHARED: std::sync::LazyLock<A2aClient> = std::sync::LazyLock::new(|| {
            let lookup: Arc<dyn HostLookup> = Arc::new(SystemLookup);
            A2aClient {
                http: edge_http(Arc::clone(&lookup), Arc::new(a2a_peer), |builder| {
                    builder.timeout(Duration::from_secs(30))
                }),
                http_private_network: edge_http(lookup, a2a_peer_with_bypass(true), |builder| {
                    builder.timeout(Duration::from_secs(30))
                }),
                limits: A2aLimits::default(),
            }
        });
        SHARED.clone()
    }

    /// A client for driving a delegation stream.
    ///
    /// Bounds silence rather than duration — see [`DELEGATION_READ_TIMEOUT`].
    ///
    /// Built once for the process, like [`new`](Self::new): every agent has
    /// a delegation tool, and each used to build these two clients again.
    pub fn for_delegation() -> Self {
        static SHARED: std::sync::LazyLock<A2aClient> = std::sync::LazyLock::new(|| {
            let lookup: Arc<dyn HostLookup> = Arc::new(SystemLookup);
            A2aClient {
                http: edge_http(
                    Arc::clone(&lookup),
                    Arc::new(a2a_peer),
                    delegation_timeouts(DELEGATION_READ_TIMEOUT),
                ),
                http_private_network: edge_http(
                    lookup,
                    a2a_peer_with_bypass(true),
                    delegation_timeouts(DELEGATION_READ_TIMEOUT),
                ),
                limits: A2aLimits::default(),
            }
        });
        SHARED.clone()
    }

    /// [`for_delegation`](Self::for_delegation) with the silence budget a test
    /// can wait for. The production one is minutes; nothing in CI should be.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_delegation_with_read_timeout(read: Duration) -> Self {
        let lookup: Arc<dyn HostLookup> = Arc::new(SystemLookup);
        Self {
            http: edge_http(
                Arc::clone(&lookup),
                Arc::new(a2a_peer),
                delegation_timeouts(read),
            ),
            http_private_network: edge_http(
                lookup,
                a2a_peer_with_bypass(true),
                delegation_timeouts(read),
            ),
            limits: A2aLimits {
                idle_timeout: read,
                ..A2aLimits::default()
            },
        }
    }

    /// A delegation client resolving names through `lookup`, a stub in
    /// tests, under the production [`a2a_peer`] policy — and, for an agent
    /// with the opt-in, [`a2a_peer_with_bypass`]`(true)` over the same
    /// stubbed `lookup`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_lookup(lookup: Arc<dyn HostLookup>) -> Self {
        Self {
            http: edge_http(
                Arc::clone(&lookup),
                Arc::new(a2a_peer),
                delegation_timeouts(DELEGATION_READ_TIMEOUT),
            ),
            http_private_network: edge_http(
                lookup,
                a2a_peer_with_bypass(true),
                delegation_timeouts(DELEGATION_READ_TIMEOUT),
            ),
            limits: A2aLimits::default(),
        }
    }

    /// This client with other bounds on what a peer may send.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_limits(mut self, limits: A2aLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Which of the two clients to use for `config`: the default, or —
    /// only when its AGE-806 opt-in is set — the one whose resolver admits
    /// private ranges for the addresses this agent's name resolves to.
    fn http_for(&self, config: &A2aAgentConfig) -> &reqwest::Client {
        if config.allow_private_network {
            &self.http_private_network
        } else {
            &self.http
        }
    }

    /// Fetch the agent card from `<base_url>/.well-known/agent.json`.
    ///
    /// Returns `None` when the endpoint is unreachable or returns unexpected JSON.
    pub async fn fetch_agent_card(&self, config: &A2aAgentConfig) -> Result<AgentCard> {
        ensure_callable(&config.url)?;
        // Strip trailing slash and append the well-known path.
        let base = config.url.trim_end_matches('/');
        let card_url = format!("{}/.well-known/agent.json", base);

        debug!(url = %card_url, "Fetching A2A agent card");

        let req = authorized(self.http_for(config).get(&card_url), config);
        let resp = send_checked(req, &card_url, "agent card request").await?;
        let body = read_json_capped(resp, self.limits.max_event_bytes, "agent card").await?;

        let name = body
            .get("name")
            .or_else(|| body.get("displayName"))
            .and_then(|v| v.as_str())
            .unwrap_or(&config.name)
            .to_string();

        let description = body
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let skills: Vec<String> = body
            .get("skills")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        s.get("name")
                            .or(Some(s))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let supports_streaming = body
            .pointer("/capabilities/streaming")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        info!(
            url = %card_url,
            agent = %name,
            skill_count = skills.len(),
            streaming = supports_streaming,
            "A2A agent card fetched successfully"
        );

        Ok(AgentCard {
            name,
            description,
            skills,
            supports_streaming,
        })
    }

    /// Send a `message/send` JSON-RPC request to the remote A2A agent.
    ///
    /// Returns the plain-text response extracted from the task artifacts.
    pub async fn send_message(&self, config: &A2aAgentConfig, prompt: &str) -> Result<String> {
        ensure_callable(&config.url)?;
        let url = config.url.trim_end_matches('/').to_string();

        let task_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "message/send",
            "params": {
                "message": {
                    "parts": [{ "type": "text", "text": prompt }]
                },
                "taskId": task_id
            }
        });

        debug!(url = %url, agent = %config.name, "Sending A2A message/send");

        let req = authorized(self.http_for(config).post(&url).json(&body), config);
        let resp = send_checked(req, &url, "message/send").await?;
        let value =
            read_json_capped(resp, self.limits.max_event_bytes, "message/send response").await?;

        // Check for JSON-RPC error
        if let Some(err) = value.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            bail!("A2A agent returned error: {}", msg);
        }

        let text = task_outcome(&value)?;
        info!(agent = %config.name, "A2A message/send completed");
        Ok(text)
    }

    /// Send a `message/stream` JSON-RPC request and return an SSE event stream.
    ///
    /// The returned stream yields [`A2aStreamEvent`] items as the remote agent
    /// processes the request.  The stream ends after the final event (a
    /// `TaskStatusUpdateEvent` with `final: true`).
    ///
    /// Falls back to [`send_message`](Self::send_message) wrapped in a
    /// single-item stream if the remote agent does not support streaming.
    pub async fn send_message_stream(
        &self,
        config: &A2aAgentConfig,
        prompt: &str,
    ) -> Result<BoxStream<'static, Result<A2aStreamEvent>>> {
        use reqwest::header;

        ensure_callable(&config.url)?;
        let url = config.url.trim_end_matches('/').to_string();

        let task_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "message/stream",
            "params": {
                "message": {
                    "parts": [{ "type": "text", "text": prompt }]
                },
                "taskId": task_id
            }
        });

        debug!(url = %url, agent = %config.name, "Sending A2A message/stream");

        let req = authorized(self.http_for(config).post(&url).json(&body), config);
        let resp = send_checked(req, &url, "message/stream").await?;

        // Check Content-Type — if not SSE, the server likely doesn't support
        // streaming and returned a normal JSON-RPC response.
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if !content_type.contains("text/event-stream") {
            // Treat as a regular JSON response (same as message/send).
            let value = read_json_capped(
                resp,
                self.limits.max_event_bytes,
                "non-streaming message/stream response",
            )
            .await?;

            let tid = value
                .pointer("/result/id")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();

            // A JSON-RPC error, or a failed/canceled task, is a failure --
            // not a completed task with an empty answer.
            let failure = match value.get("error") {
                Some(err) => Some(
                    err.get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error")
                        .to_string(),
                ),
                None => task_outcome(&value).err().map(|e| e.to_string()),
            };
            let text = task_outcome(&value).unwrap_or_default();
            if let Some(reason) = failure {
                let stream = futures::stream::iter(vec![Ok(A2aStreamEvent::StatusUpdate {
                    task_id: tid,
                    state: "failed".to_string(),
                    is_final: true,
                    message: Some(reason),
                    metadata: None,
                })]);
                return Ok(Box::pin(stream));
            }

            let stream = futures::stream::iter(vec![
                Ok(A2aStreamEvent::StatusUpdate {
                    task_id: tid.clone(),
                    state: "completed".to_string(),
                    is_final: true,
                    message: None,
                    metadata: None,
                }),
                Ok(A2aStreamEvent::ArtifactUpdate {
                    task_id: tid,
                    text,
                    last_chunk: true,
                }),
            ]);

            return Ok(Box::pin(stream));
        }

        // Parse the SSE byte stream into A2aStreamEvent items, within the
        // limits: an event, the whole stream and any silence are bounded.
        let byte_stream = resp.bytes_stream();
        let limits = self.limits;
        let event_stream = async_stream::stream! {
            use futures::StreamExt;

            let mut buffer: Vec<u8> = Vec::new();
            let mut stream = byte_stream;
            let mut total = 0usize;

            loop {
                let result = match tokio::time::timeout(limits.idle_timeout, stream.next()).await {
                    Ok(Some(result)) => result,
                    Ok(None) => break,
                    Err(_) => {
                        yield Err(anyhow::anyhow!(
                            "A2A stream from {url} sent nothing for {:?}; giving up on it",
                            limits.idle_timeout
                        ));
                        return;
                    }
                };
                let bytes = match result {
                    Ok(b) => b,
                    Err(e) => {
                        yield Err(anyhow::anyhow!("SSE stream error: {}", e));
                        return;
                    }
                };
                total += bytes.len();
                if total > limits.max_stream_bytes {
                    yield Err(anyhow::anyhow!(
                        "A2A stream from {url} exceeds the {}-byte stream cap; refusing it",
                        limits.max_stream_bytes
                    ));
                    return;
                }
                let piece = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
                buffer.extend_from_slice(piece.as_bytes());

                // SSE events are separated by double newlines.
                while let Some(pos) = buffer.windows(2).position(|w| w == b"\n\n") {
                    if pos > limits.max_event_bytes {
                        yield Err(event_over_cap(&url, limits.max_event_bytes));
                        return;
                    }
                    let event_block = String::from_utf8_lossy(&buffer[..pos]).into_owned();
                    buffer.drain(..pos + 2);

                    if let Some(msg) = parse_sse_error(&event_block) {
                        yield Err(anyhow::anyhow!("A2A agent returned an error: {msg}"));
                        return;
                    }
                    if let Some(evt) = parse_sse_event(&event_block) {
                        let is_final = matches!(&evt, A2aStreamEvent::StatusUpdate { is_final: true, .. });
                        yield Ok(evt);
                        if is_final {
                            return;
                        }
                    }
                }

                // An unfinished event already over the cap will not shrink.
                if buffer.len() > limits.max_event_bytes {
                    yield Err(event_over_cap(&url, limits.max_event_bytes));
                    return;
                }
            }

            // Process any remaining data in the buffer.
            let rest = String::from_utf8_lossy(&buffer).replace('\r', "\n");
            if !rest.trim().is_empty() {
                if let Some(msg) = parse_sse_error(&rest) {
                    yield Err(anyhow::anyhow!("A2A agent returned an error: {msg}"));
                } else if let Some(evt) = parse_sse_event(&rest) {
                    yield Ok(evt);
                }
            }
        };

        Ok(Box::pin(event_stream))
    }
}

impl A2aClient {
    /// Answer a task parked in `input-required`.
    ///
    /// A2A resumes a task with `message/send` carrying the task's id on the
    /// message; the answers ride in the message's `metadata` under
    /// [`CLARIFICATION_METADATA_KEY`], and a text part spells them out for
    /// a reader that only reads text. The task's stream, which the caller
    /// is still consuming, is where the task's progress continues.
    pub async fn send_task_input(
        &self,
        config: &A2aAgentConfig,
        task_id: &str,
        request_id: &str,
        answers: &[ClarificationAnswer],
    ) -> Result<()> {
        ensure_callable(&config.url)?;
        let url = config.url.trim_end_matches('/').to_string();
        let text = answers
            .iter()
            .map(|a| format!("{}: {}", a.id, a.answer))
            .collect::<Vec<_>>()
            .join("\n");
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "message/send",
            "params": {
                "message": {
                    "taskId": task_id,
                    "parts": [{ "type": "text", "text": text }],
                    "metadata": {
                        CLARIFICATION_METADATA_KEY: {
                            "requestId": request_id,
                            "answers": answers,
                        }
                    }
                }
            }
        });

        debug!(url = %url, agent = %config.name, task = %task_id, "Answering a parked A2A task");

        let req = authorized(self.http_for(config).post(&url).json(&body), config);
        let resp = send_checked(req, &url, "message/send").await?;
        let value =
            read_json_capped(resp, self.limits.max_event_bytes, "message/send response").await?;
        if let Some(err) = value.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            bail!("A2A agent refused the answer: {}", msg);
        }
        Ok(())
    }
}

fn event_over_cap(url: &str, max: usize) -> anyhow::Error {
    anyhow::anyhow!("an A2A stream event from {url} exceeds the {max}-byte event cap; refusing it")
}

impl Default for A2aClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Turn CRLF and lone CR into LF over the whole buffer, so a separator cut
/// across network pieces is still found. A trailing CR stays as it is: the
/// next piece may start with the LF that completes it.
fn normalize_newlines(buffer: &mut Vec<u8>) {
    let mut out = Vec::with_capacity(buffer.len());
    let mut i = 0;
    while i < buffer.len() {
        match buffer[i] {
            b'\r' if i + 1 == buffer.len() => out.push(b'\r'),
            b'\r' => {
                out.push(b'\n');
                if buffer[i + 1] == b'\n' {
                    i += 1;
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    *buffer = out;
}
