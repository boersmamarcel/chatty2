//! The one-time upload of the memories already in `memory.mv2` (AGE-2529).
//!
//! Each entry goes to the server under an id made from its content
//! ([`import_id`]), so a second run, or a second device holding the same
//! entry, sends the same id and the server's idempotent create keeps one
//! row. The server's `PUT` takes no `created_at`: a merged entry keeps the
//! time of whichever device uploaded first.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::api::{HiveMemoryApi, PutResult};
use super::state::SyncState;
use super::wire::NewMemoryBody;
use crate::memory::{MemoryEntry, MemoryId, MemoryStore, NewMemory, Scope, secret_scan};

const LEGACY_PREFIX: &str = "legacy-";

/// A deterministic id from the content: the same text and title give the
/// same id on every device, whatever the local id or the whitespace around.
pub fn import_id(entry: &MemoryEntry) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"chatty-memory-import-v1\0");
    hasher.update(entry.text.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.title.as_deref().unwrap_or("").trim().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// What an upload would do. Holds ids and reasons, never memory text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportPlan {
    pub to_send: Vec<MemoryEntry>,
    /// Refused by the secret scan: never sent. Id and reason.
    pub skipped_secret: Vec<(MemoryId, String)>,
    pub skipped_project: Vec<MemoryId>,
    /// Still on a `legacy-` id, which has no stable UUID yet.
    pub skipped_legacy: Vec<MemoryId>,
    /// Their import id is already in the uploaded set (or repeats an entry
    /// earlier in the list).
    pub already_done: Vec<MemoryId>,
}

/// Progress after an entry: `done` of `total` answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportProgress {
    pub done: usize,
    pub total: usize,
}

/// What a finished run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Entries the server answered for (created, already there, or deleted
    /// there).
    pub done: usize,
    /// The server refused these: id and reason. Not retried.
    pub refused: Vec<(MemoryId, String)>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The network failed or the session ended; run again to resume.
    #[error("the upload was interrupted after {done} entries; {left} are left")]
    Interrupted { done: usize, left: usize },
    #[error("could not read the local memories: {0}")]
    Store(String),
    #[error("could not save the upload progress: {0:#}")]
    State(anyhow::Error),
}

fn as_new_memory(entry: &MemoryEntry) -> NewMemory {
    NewMemory {
        text: entry.text.clone(),
        title: entry.title.clone(),
        tags: entry.tags.clone(),
        scope: entry.provenance.scope,
        source_conversation: entry.provenance.source_conversation.clone(),
        author: Some(entry.provenance.author.clone()),
        tainted: entry.provenance.tainted,
        embedding: None,
    }
}

/// Split the local entries into what to send and what to leave.
pub async fn plan<S: MemoryStore + ?Sized>(
    store: &S,
    state: &SyncState,
) -> Result<ImportPlan, ImportError> {
    let entries = store
        .export()
        .await
        .map_err(|error| ImportError::Store(error.to_string()))?;
    let mut plan = ImportPlan::default();
    let mut seen = BTreeSet::new();
    for entry in entries {
        if entry.id.0.starts_with(LEGACY_PREFIX) {
            // Wave 1 gives a legacy entry its UUID only when it rewrites the
            // entry (a delete); there is no call for it here.
            plan.skipped_legacy.push(entry.id);
        } else if entry.provenance.scope == Scope::Project {
            plan.skipped_project.push(entry.id);
        } else if let Err(error) = secret_scan::check(&as_new_memory(&entry), &[]) {
            let reason = match error {
                crate::memory::MemoryError::Refused { reason } => reason,
                other => other.to_string(),
            };
            plan.skipped_secret.push((entry.id, reason));
        } else {
            let id = import_id(&entry).to_string();
            if state.import_uploaded.contains(&id) || !seen.insert(id) {
                plan.already_done.push(entry.id);
            } else {
                plan.to_send.push(entry);
            }
        }
    }
    Ok(plan)
}

fn body_for(entry: &MemoryEntry) -> NewMemoryBody {
    let p = &entry.provenance;
    let imported = p.author.trim().is_empty() || p.author == "unknown";
    NewMemoryBody {
        text: entry.text.clone(),
        title: entry.title.clone(),
        tags: entry.tags.clone(),
        scope: p.scope,
        source_conversation: Some(
            p.source_conversation
                .clone()
                .unwrap_or_else(|| "none".to_string()),
        ),
        author: if imported {
            "imported".to_string()
        } else {
            p.author.clone()
        },
        created_at: None,
        tainted: p.tainted,
    }
}

/// Upload the planned entries (or only `selected` ones), recording each in
/// `state` and the sidecar file after the server answers.
pub async fn run<S: MemoryStore + ?Sized>(
    api: &dyn HiveMemoryApi,
    store: &S,
    state: &mut SyncState,
    selected: Option<&[MemoryId]>,
    mut on_progress: impl FnMut(ImportProgress),
) -> Result<ImportReport, ImportError> {
    let plan = plan(store, state).await?;
    let entries: Vec<MemoryEntry> = plan
        .to_send
        .into_iter()
        .filter(|e| selected.is_none_or(|ids| ids.contains(&e.id)))
        .collect();
    let total = entries.len();
    let mut report = ImportReport::default();
    for entry in &entries {
        let remote = import_id(entry).to_string();
        match api.put(&remote, &body_for(entry), None).await {
            // `Stale` cannot happen on a create; the entry is there anyway.
            Ok(PutResult::Stored { version }) => {
                state.links.insert(entry.id.0.clone(), remote.clone());
                state.versions.insert(remote.clone(), version);
                state.import_uploaded.insert(remote);
                state.save().map_err(ImportError::State)?;
                report.done += 1;
            }
            Ok(PutResult::Stale { .. } | PutResult::Gone) => {
                state.links.insert(entry.id.0.clone(), remote.clone());
                state.import_uploaded.insert(remote);
                state.save().map_err(ImportError::State)?;
                report.done += 1;
            }
            Ok(PutResult::Refused(reason)) => report.refused.push((entry.id.clone(), reason)),
            Err(error) => {
                tracing::warn!(%error, "memory upload interrupted");
                return Err(ImportError::Interrupted {
                    done: report.done,
                    left: total - report.done - report.refused.len(),
                });
            }
        }
        on_progress(ImportProgress {
            done: report.done + report.refused.len(),
            total,
        });
    }
    Ok(report)
}
