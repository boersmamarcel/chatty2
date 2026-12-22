//! Startup of the services a run needs: the session record, the deferred
//! services, memory sync, the embedding service and the MCP servers.

use chatty_core::services::McpService;
use chatty_core::settings::models::providers_store::ProviderConfig;
use std::path::Path;
use tracing::{info, warn};

use crate::cli::ResumeBriefMode;
use crate::{headless, hive_auth, memory_offer};

/// Read the session record an earlier leader of `team` left in `workspace`
/// and, under `--resume-brief auto`, open the first turn with the brief built
/// from it and the workspace's git facts; then mark this session as running
/// and have the runner record its end (AGE-922).
pub(crate) async fn start_session_record(
    engine: &mut headless::HeadlessRunner,
    team: &str,
    workspace: &Path,
    mode: ResumeBriefMode,
) {
    use chatty_core::services::resume_brief::{
        SessionRecord, load_record, render_resume_brief, snapshot_workspace, store_record,
    };
    if mode == ResumeBriefMode::Auto
        && let Some(previous) = load_record(workspace, team)
    {
        let snapshot = snapshot_workspace(workspace).await;
        engine.set_resume_brief(render_resume_brief(snapshot.as_ref(), &previous));
        eprintln!("Resuming team {team}: the first turn opens with a resume brief.");
    }
    if let Err(error) = store_record(workspace, team, &SessionRecord::started()).await {
        eprintln!("session record: {error:#}");
    }
    engine.set_session_record(workspace.to_path_buf(), team.to_string());
}

/// Load all deferred services concurrently (MCP, memory, user secrets, search settings).
pub(crate) async fn load_deferred_services(
    execution_settings: &chatty_core::settings::models::ExecutionSettingsModel,
) -> (
    Vec<(String, String)>,
    Option<McpService>,
    Option<chatty_core::services::MemoryService>,
    Option<chatty_core::settings::models::search_settings::SearchSettingsModel>,
) {
    let memory_enabled = execution_settings.memory_enabled;
    tokio::join!(
        async {
            match chatty_core::user_secrets_repository().load().await {
                Ok(secrets) => secrets.as_env_pairs(),
                Err(e) => {
                    eprintln!("warning: user secrets not loaded: {e}");
                    vec![]
                }
            }
        },
        start_mcp_servers(),
        async {
            if !memory_enabled {
                info!("Agent memory disabled by settings");
                return None;
            }
            let Some(data_dir) = chatty_core::services::memory_service::memory_data_dir() else {
                warn!("Could not determine data directory for agent memory");
                return None;
            };
            match chatty_core::services::MemoryService::open_or_create(&data_dir).await {
                Ok(service) => {
                    info!("Agent memory service initialized");
                    start_memory_sync(&service, &data_dir).await;
                    Some(service)
                }
                Err(e) => {
                    warn!(error = ?e, "Failed to initialize agent memory service");
                    None
                }
            }
        },
        async {
            match chatty_core::search_settings_repository().load().await {
                Ok(settings) => Some(settings),
                Err(e) => {
                    // Loud, like the user secrets above: without them a
                    // configured provider is silently replaced by the
                    // keyless engines (AGE-1293). A fixed message: a parse
                    // error can quote a value from the file, such as a key
                    // pasted into the wrong field.
                    let _ = e;
                    eprintln!(
                        "warning: search_settings.json in the chatty config directory could not be read or parsed; searching keyless"
                    );
                    tracing::warn!("Failed to load search settings, using None");
                    None
                }
            }
        },
    )
}

/// Keep the memory in step with Hive in the background, when signed in. Signed
/// out, nothing changes: no loop, no sidecar, no request (AGE-2543). The agent
/// factory picks the synced store up from the process-wide install.
pub(crate) async fn start_memory_sync(
    service: &chatty_core::services::MemoryService,
    data_dir: &Path,
) {
    {
        let Some(auth) = hive_auth::signed_in_session().await else {
            return;
        };
        let desktop = chatty_core::hive_settings_repository()
            .load()
            .await
            .unwrap_or_default();
        let hive_url = chatty_core::tui_hive::hive_url(&desktop).to_string();
        let secrets = match chatty_core::user_secrets_repository().load().await {
            Ok(secrets) => secrets
                .as_env_pairs()
                .into_iter()
                .map(|(_, value)| value)
                .collect(),
            Err(_) => Vec::new(),
        };
        let store = chatty_core::memory::mv2::Mv2MemoryStore::new(service.clone())
            .with_saved_secrets(secrets);
        let sync = std::sync::Arc::new(chatty_core::memory::sync::MemorySyncService::with_store(
            store,
            &hive_url,
            Some(auth),
            data_dir,
        ));
        sync.start();
        memory_offer::remember(sync.clone());
        chatty_core::memory::sync::service::install(sync);
        info!("Memory sync with Hive started");
    }
}

/// Initialize embedding service for semantic memory search (if configured).
pub(crate) async fn init_embedding_service(
    execution_settings: &chatty_core::settings::models::ExecutionSettingsModel,
    providers: &[ProviderConfig],
    memory_service: &Option<chatty_core::services::MemoryService>,
) -> Option<chatty_core::services::EmbeddingService> {
    if !execution_settings.embedding_enabled {
        return None;
    }

    let (embed_provider_type, embed_model) = match (
        execution_settings.embedding_provider.as_ref(),
        execution_settings.embedding_model.as_ref(),
    ) {
        (Some(pt), Some(m)) => (pt, m),
        _ => {
            info!("Semantic search enabled but no embedding provider/model configured");
            return None;
        }
    };

    let embed_provider_config = providers
        .iter()
        .find(|p| &p.provider_type == embed_provider_type);
    let api_key = embed_provider_config.and_then(|p| p.api_key.as_deref());
    let base_url = embed_provider_config.and_then(|p| p.base_url.as_deref());

    let is_azure_entra = *embed_provider_type
        == chatty_core::settings::models::providers_store::ProviderType::AzureOpenAI
        && embed_provider_config.map(|p| p.azure_auth_method())
            == Some(chatty_core::settings::models::providers_store::AzureAuthMethod::EntraId);

    let svc = if is_azure_entra {
        chatty_core::services::embedding_service::try_create_azure_entra_embedding_service(
            embed_model,
            base_url,
        )
        .await
    } else {
        chatty_core::services::embedding_service::try_create_embedding_service(
            embed_provider_type,
            embed_model,
            api_key,
            base_url,
        )
    };

    // Enable vector index on memory service if embedding service is available
    if let (Some(embed_svc), Some(mem_svc)) = (&svc, memory_service) {
        if let Err(e) = mem_svc.enable_vec().await {
            warn!(error = ?e, "Failed to enable vector index on memory service");
        } else if let Err(e) = mem_svc.set_vec_model(&embed_svc.model_identifier()).await {
            warn!(error = ?e, "Failed to set vector model — falling back to BM25-only");
        }
    }

    svc
}

pub(crate) async fn start_mcp_servers() -> Option<McpService> {
    let mcp_repo = chatty_core::mcp_repository();
    let mut servers = match mcp_repo.load_all().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = ?e, "Failed to load MCP server configs");
            vec![]
        }
    };

    // Load extensions and ensure the built-in Hive MCP server exists
    let ext_repo = chatty_core::extensions_repository();
    let hive_repo = chatty_core::hive_settings_repository();
    let (ext_result, hive_result) = tokio::join!(ext_repo.load(), hive_repo.load());

    let mut extensions = ext_result.unwrap_or_default();
    // A file that did not load was already reported at startup.
    let hive_settings = hive_result.unwrap_or_default();

    let hive_added = chatty_core::install::ensure_default_hive_mcp(
        hive_settings.registry_url(),
        &mut extensions,
    );
    if hive_added
        && !servers.iter().any(|s| s.name == "hive")
        && let Some(hive) = extensions
            .mcp_server_configs()
            .into_iter()
            .find(|s| s.name == "hive")
    {
        servers.push(hive);
    }
    // Seed the curated catalog of well-known external MCP servers
    // (Hugging Face, Notion, Atlassian, …). Entries default to disabled.
    let curated_added =
        chatty_core::curated_mcp::ensure_curated_mcp_servers(&mut extensions, &mut servers);

    // Merge enabled MCP servers from extensions into the server list
    for ext_server in extensions.mcp_servers() {
        if !servers.iter().any(|s| s.name == ext_server.name) {
            servers.push(ext_server.clone());
        }
    }

    // Persist if we added the default Hive MCP entry or any curated entries
    if hive_added || curated_added {
        if let Err(e) = ext_repo.save(extensions).await {
            tracing::warn!(error = ?e, "Failed to persist seeded MCP extensions");
        }
        if let Err(e) = mcp_repo.save_all(servers.clone()).await {
            tracing::warn!(error = ?e, "Failed to persist MCP servers after seeding defaults");
        }
    }

    let enabled_servers: Vec<_> = servers.into_iter().filter(|s| s.enabled).collect();
    if enabled_servers.is_empty() {
        return None;
    }

    let service = McpService::new();

    let svc = service.clone();
    tokio::spawn(async move {
        if let Err(e) = svc.connect_all(enabled_servers).await {
            tracing::error!(error = ?e, "Failed to connect to MCP servers");
        }
    });

    Some(service)
}
