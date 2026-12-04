//! Memory sync: the desktop's `memory.mv2` as a cache and offline copy of the
//! memory Hive holds for the signed-in person (AGE-2528).
//!
//! The same engine shape as conversation sync
//! ([`crate::services::hive_sync`]): [`pull`] pages the server's changes into
//! a [`SyncableStore`], [`drain`] sends what [`SyncedMemoryStore`] queued
//! while offline, and [`SyncState`] keeps the cursor, the versions and the
//! queue in a sidecar file. Nothing here touches a frontend.

pub mod api;
pub mod engine;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod import;
pub mod offer;
pub mod queue;
pub mod service;
pub mod state;
pub mod store;
pub mod wire;

#[cfg(test)]
mod import_tests;
#[cfg(test)]
mod service_tests;
#[cfg(test)]
mod tests;

pub use api::{ApiError, HiveMemoryApi, HttpHiveMemoryApi, PutResult};
pub use engine::{PullReport, pull};
pub use import::{ImportError, ImportPlan, ImportProgress, ImportReport, import_id, plan, run};
pub use queue::{DrainReport, drain};
pub use service::{MemorySyncService, SyncIntervals};
pub use state::{ImportChoice, QueueItem, SIDECAR_FILE, SyncState};
pub use store::SyncedMemoryStore;
