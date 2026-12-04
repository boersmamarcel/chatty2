//! A scripted [`HiveMemoryApi`] for tests: an in-memory server with
//! versions, tombstones, a settable floor and an unreachable switch.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::api::{ApiError, HiveMemoryApi, PutResult};
use super::wire::{ChangesPage, NewMemoryBody, RemoteChange, RemoteMemory};
use crate::repositories::conversation_repository::BoxFuture;

#[derive(Default)]
struct State {
    /// Id → (memory, seq of its last change).
    entries: BTreeMap<String, (RemoteMemory, u64)>,
    /// Id → seq of its deletion.
    tombstones: BTreeMap<String, u64>,
    seq: u64,
    /// A cursor below this is answered 410 (`since=0` never is).
    floor: u64,
    unreachable: bool,
    refuse_puts: bool,
    calls: usize,
    /// Every put that arrived: (id, If-Match).
    puts: Vec<(String, Option<i64>)>,
    deletes: Vec<String>,
}

/// An in-memory chatty-server memory store. A cursor is the seq of the last
/// change listed.
#[derive(Clone, Default)]
pub struct FakeHiveMemory {
    state: Arc<Mutex<State>>,
}

impl FakeHiveMemory {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Create an entry, or save a new version of it; returns the version.
    pub fn save(&self, id: &str, text: &str) -> i64 {
        self.save_memory(RemoteMemory {
            id: id.to_string(),
            text: text.to_string(),
            title: None,
            tags: BTreeMap::new(),
            scope: Default::default(),
            source_conversation: None,
            author: "other device".to_string(),
            created_at: None,
            tainted: false,
            version: 0,
        })
    }

    /// As [`save`](Self::save), for a whole memory (its `version` is set here).
    pub fn save_memory(&self, mut memory: RemoteMemory) -> i64 {
        let mut state = self.lock();
        state.seq += 1;
        let seq = state.seq;
        state.tombstones.remove(&memory.id);
        memory.version = state
            .entries
            .get(&memory.id)
            .map_or(1, |(old, _)| old.version + 1);
        let version = memory.version;
        state.entries.insert(memory.id.clone(), (memory, seq));
        version
    }

    /// Delete an entry, leaving a tombstone.
    pub fn delete_entry(&self, id: &str) {
        let mut state = self.lock();
        state.seq += 1;
        let seq = state.seq;
        if state.entries.remove(id).is_some() {
            state.tombstones.insert(id.to_string(), seq);
        }
    }

    /// Cursors below the server's newest change now expire (a pruned
    /// tombstone); a full sync does not.
    pub fn expire_cursors(&self) {
        let mut state = self.lock();
        state.floor = state.seq;
        state.tombstones.clear();
    }

    /// Make every call fail like a network error, or work again.
    pub fn set_unreachable(&self, unreachable: bool) {
        self.lock().unreachable = unreachable;
    }

    /// Answer every put 422.
    pub fn set_refuse_puts(&self, refuse: bool) {
        self.lock().refuse_puts = refuse;
    }

    /// Requests that reached the server (unreachable ones are not counted).
    pub fn calls(&self) -> usize {
        self.lock().calls
    }

    /// The puts that arrived: id and `If-Match`.
    pub fn puts(&self) -> Vec<(String, Option<i64>)> {
        self.lock().puts.clone()
    }

    pub fn deletes(&self) -> Vec<String> {
        self.lock().deletes.clone()
    }

    /// The text the server holds for `id`.
    pub fn text(&self, id: &str) -> Option<String> {
        self.lock().entries.get(id).map(|(m, _)| m.text.clone())
    }

    pub fn version(&self, id: &str) -> Option<i64> {
        self.lock().entries.get(id).map(|(m, _)| m.version)
    }
}

fn unreachable_error() -> ApiError {
    anyhow::anyhow!("could not reach the server").into()
}

impl HiveMemoryApi for FakeHiveMemory {
    fn changes_since(
        &self,
        cursor: &str,
        limit: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
        let mut state = self.lock();
        let result = if state.unreachable {
            Err(unreachable_error())
        } else {
            state.calls += 1;
            match cursor.parse::<u64>() {
                Err(_) => Err(anyhow::anyhow!("malformed cursor").into()),
                Ok(after) if after != 0 && after < state.floor => Err(ApiError::CursorExpired),
                Ok(after) => {
                    let mut changes: Vec<(u64, RemoteChange)> = state
                        .entries
                        .values()
                        .filter(|(_, seq)| *seq > after)
                        .map(|(m, seq)| (*seq, RemoteChange::Upsert(m.clone())))
                        .chain(
                            state
                                .tombstones
                                .iter()
                                .filter(|(_, seq)| **seq > after)
                                .map(|(id, seq)| (*seq, RemoteChange::Deleted { id: id.clone() })),
                        )
                        .collect();
                    changes.sort_by_key(|(seq, _)| *seq);
                    let more = changes.len() > limit;
                    changes.truncate(limit);
                    let next = if more {
                        changes.last().map_or(after, |(seq, _)| *seq)
                    } else {
                        state.seq.max(state.floor).max(after)
                    };
                    let received = changes.len();
                    Ok(ChangesPage {
                        changes: changes.into_iter().map(|(_, c)| c).collect(),
                        next_cursor: Some(next.to_string()),
                        received,
                    })
                }
            }
        };
        Box::pin(async move { result })
    }

    fn put(
        &self,
        id: &str,
        body: &NewMemoryBody,
        if_match: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
        let mut state = self.lock();
        let result = if state.unreachable {
            Err(unreachable_error())
        } else {
            state.calls += 1;
            state.puts.push((id.to_string(), if_match));
            if state.refuse_puts {
                Ok(PutResult::Refused("refused by the fake".to_string()))
            } else if state.tombstones.contains_key(id) {
                Ok(PutResult::Gone)
            } else {
                let current = state.entries.get(id).map(|(m, _)| m.version);
                match (current, if_match) {
                    (Some(version), have) if have != Some(version) => {
                        Ok(PutResult::Stale { version })
                    }
                    _ => {
                        drop(state);
                        let version = self.save_memory(RemoteMemory {
                            id: id.to_string(),
                            text: body.text.clone(),
                            title: body.title.clone(),
                            tags: body.tags.clone(),
                            scope: body.scope,
                            source_conversation: body.source_conversation.clone(),
                            author: body.author.clone(),
                            created_at: body.created_at,
                            tainted: body.tainted,
                            version: 0,
                        });
                        Ok(PutResult::Stored { version })
                    }
                }
            }
        };
        Box::pin(async move { result })
    }

    fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>> {
        let result = {
            let mut state = self.lock();
            if state.unreachable {
                Err(unreachable_error())
            } else {
                state.calls += 1;
                state.deletes.push(id.to_string());
                drop(state);
                // A missing entry is a 404, which counts as done.
                self.delete_entry(id);
                Ok(())
            }
        };
        Box::pin(async move { result })
    }
}
