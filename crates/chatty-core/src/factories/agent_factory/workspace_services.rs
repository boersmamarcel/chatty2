use anyhow::Result;

use crate::services::filesystem_service::FileSystemService;
use crate::services::git_service::GitService;
use crate::services::search_service::CodeSearchService;

/// Workspace-scoped services that depend only on the workspace directory:
/// `FileSystemService::new`, `CodeSearchService::new`, and `GitService::new`
/// all take just the directory, so a second agent build against the same
/// workspace can reuse them instead of re-walking the filesystem or
/// re-spawning git subprocesses (50-200ms) on every conversation
/// open/switch/rebuild (finding B5, AGE-240).
#[derive(Clone, Default)]
pub(super) struct WorkspaceServices {
    pub(super) fs: Option<std::sync::Arc<FileSystemService>>,
    pub(super) search: Option<std::sync::Arc<CodeSearchService>>,
    pub(super) git: Option<std::sync::Arc<GitService>>,
}

/// Process-wide cache of `WorkspaceServices`, keyed by canonical workspace
/// directory. Cleared wholesale by `invalidate_workspace_services_cache()`
/// when execution settings change, so a rebuilt agent can't reuse a service
/// built under a stale configuration.
pub(super) static WORKSPACE_SERVICES_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, WorkspaceServices>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Canonicalise a workspace directory for use as a cache key, falling back
/// to the raw string when canonicalisation fails (e.g. the directory
/// doesn't exist yet) — mirrors chatty-gpui's `normalize_workspace_path`
/// (AGE-215), which normalises for the same "same directory, different
/// spelling" reason.
pub(super) fn canonical_workspace_key(workspace_dir: &str) -> String {
    std::fs::canonicalize(workspace_dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| workspace_dir.to_string())
}

/// Clear the process-wide workspace services cache. Call this when execution
/// settings change (the desktop's `AgentConfigEvent::RebuildRequired`) so a
/// rebuilt agent doesn't reuse a `FileSystemService`/`CodeSearchService`/
/// `GitService` built under a stale configuration (AGE-240).
pub fn invalidate_workspace_services_cache() {
    WORKSPACE_SERVICES_CACHE.lock().clear();
}

/// Test-only counters asserting that a second agent build against the same
/// workspace does not redo the expensive service construction (AGE-240
/// acceptance criterion).
#[cfg(test)]
pub(super) static WORKSPACE_FS_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(super) static WORKSPACE_SEARCH_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(super) static WORKSPACE_GIT_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(super) async fn get_or_build_fs_service(
    workspace_dir: &str,
) -> Result<std::sync::Arc<FileSystemService>> {
    let key = canonical_workspace_key(workspace_dir);
    if let Some(cached) = WORKSPACE_SERVICES_CACHE
        .lock()
        .get(&key)
        .and_then(|entry| entry.fs.clone())
    {
        return Ok(cached);
    }
    let service = std::sync::Arc::new(FileSystemService::new(workspace_dir).await?);
    #[cfg(test)]
    WORKSPACE_FS_SERVICE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    WORKSPACE_SERVICES_CACHE.lock().entry(key).or_default().fs = Some(service.clone());
    Ok(service)
}

pub(super) fn get_or_build_search_service(
    workspace_dir: &str,
) -> Result<std::sync::Arc<CodeSearchService>> {
    let key = canonical_workspace_key(workspace_dir);
    if let Some(cached) = WORKSPACE_SERVICES_CACHE
        .lock()
        .get(&key)
        .and_then(|entry| entry.search.clone())
    {
        return Ok(cached);
    }
    let service = std::sync::Arc::new(CodeSearchService::new(workspace_dir)?);
    #[cfg(test)]
    WORKSPACE_SEARCH_SERVICE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    WORKSPACE_SERVICES_CACHE
        .lock()
        .entry(key)
        .or_default()
        .search = Some(service.clone());
    Ok(service)
}
