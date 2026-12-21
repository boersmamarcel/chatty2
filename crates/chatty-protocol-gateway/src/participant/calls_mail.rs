use super::*;

/// Take everything waiting on `list`, as its recipient reads it.
pub(super) fn deliver(list: &mut PendingList) -> Vec<String> {
    list.take_all().iter().map(Message::wrapped).collect()
}

/// One `message` row with outcome `dropped` per message that will never
/// reach `to`.
pub(super) fn write_dropped(edges: &Option<Arc<Mutex<EdgeLog>>>, dropped: &[Message], to: &str) {
    for message in dropped {
        debug!(from = %message.from_name, %to, id = %message.id, "Dropped a message with its recipient");
        EdgeGuard {
            log: edges.clone(),
            from: message.from_name.clone(),
            to: to.to_string(),
            chain: vec![message.from_name.clone()],
            bytes: message.bytes() as u64,
            outcome: None,
            usd: None,
            root_task_id: None,
            sibling_names: None,
        }
        .write(EdgeKind::Message, "dropped".to_string());
    }
}

/// The handle `key` is gone: what waited for it is dropped, with a row each.
pub(super) fn drop_handle_mail(
    pending: &Mutex<HashMap<HandleKey, PendingList>>,
    edges: &Option<Arc<Mutex<EdgeLog>>>,
    key: &HandleKey,
) {
    let dropped = locked(pending)
        .remove(key)
        .map(|mut list| list.take_all())
        .unwrap_or_default();
    write_dropped(edges, &dropped, &key.name);
}

/// Drop what waits for every handle that is no longer live: ended by its
/// owner, its conversation, idleness or eviction.
pub(super) fn drop_ended_handle_mail(
    handles: &HandleStore,
    pending: &Mutex<HashMap<HandleKey, PendingList>>,
    edges: &Option<Arc<Mutex<EdgeLog>>>,
) {
    let waiting: Vec<HandleKey> = locked(pending).keys().cloned().collect();
    for key in waiting {
        if !matches!(handles.status(&key), HandleStatus::Live(_)) {
            drop_handle_mail(pending, edges, &key);
        }
    }
}

/// Messages taken for a handle's task that has not started: unless
/// [`disarm`](Self::disarm)ed (the worker started), dropping this writes a
/// `dropped` row for each, as a spawn failure or a cancelled call leaves
/// them nowhere to go (TM-4).
pub(super) struct Undelivered {
    pub(super) edges: Option<Arc<Mutex<EdgeLog>>>,
    pub(super) to: String,
    pub(super) messages: Vec<Message>,
}

impl Undelivered {
    pub(super) fn disarm(&mut self) {
        self.messages.clear();
    }
}

impl Drop for Undelivered {
    fn drop(&mut self) {
        write_dropped(&self.edges, &self.messages, &self.to);
    }
}

/// Writes a call's edge-log row when the call ends, however it ends: a call
/// whose stream is dropped before its result was cancelled.
pub(super) struct EdgeGuard {
    pub(super) log: Option<Arc<Mutex<EdgeLog>>>,
    pub(super) from: String,
    pub(super) to: String,
    /// The caller's chain, spec names root first (DP-2).
    pub(super) chain: Vec<String>,
    pub(super) bytes: u64,
    /// Set once the row is written.
    pub(super) outcome: Option<String>,
    /// The callee's reported usage, priced (DP-3).
    pub(super) usd: Option<String>,
    /// The run the row belongs to (DP-2).
    pub(super) root_task_id: Option<String>,
    /// A message row's sibling names (TM-3); `None` on any other row.
    pub(super) sibling_names: Option<Vec<String>>,
}

impl EdgeGuard {
    pub(super) fn end(&mut self, state: TaskState) {
        self.write(EdgeKind::Task, state.to_string());
    }

    pub(super) fn refused(&mut self, why: &str) {
        self.write(EdgeKind::Refusal, why.to_string());
    }

    pub(super) fn write(&mut self, kind: EdgeKind, outcome: String) {
        if self.outcome.is_some() {
            return;
        }
        self.outcome = Some(outcome.clone());
        let Some(log) = self.log.as_ref() else {
            return;
        };
        let row = EdgeRow {
            ts: EdgeRow::now_ms(),
            kind,
            from: self.from.clone(),
            to: self.to.clone(),
            scope: Some(ConversationScope::new(ROOT_SCOPE)),
            run: None,
            chain: self.chain.clone(),
            bytes: self.bytes,
            outcome,
            usd: self.usd.clone(),
            root_task_id: self.root_task_id.clone(),
            names_sibling: self.sibling_names.as_ref().map(|names| !names.is_empty()),
            sibling_names: self.sibling_names.clone(),
        };
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = log.append(&row) {
            warn!(%error, "Could not write an edge-log row");
        }
    }
}

impl Drop for EdgeGuard {
    fn drop(&mut self) {
        if self.outcome.is_none() {
            self.write(EdgeKind::Task, TaskState::Canceled.to_string());
        }
    }
}
