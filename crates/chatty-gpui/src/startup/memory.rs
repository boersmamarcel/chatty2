//! The agent memory service and the embedding service it searches with.

use gpui::*;
use tracing::{info, warn};

use crate::settings;

pub(crate) fn init_memory(cx: &mut App, memory_tx: tokio::sync::watch::Sender<bool>) {
    // Initialize the agent memory service itself. `MemoryInitSignal` is
    // already in place (above the window), so a conversation created while
    // this is still running finds the receiver and waits rather than
    // building an agent with no memory tools.
    cx.spawn(async move |cx: &mut AsyncApp| {
        // Check if memory is enabled in settings
        let memory_enabled = cx
            .update(|cx| {
                cx.try_global::<settings::models::ExecutionSettingsModel>()
                    .map(|s| s.memory_enabled)
                    .unwrap_or(true)
            })
            .unwrap_or(true);

        if memory_enabled {
            if let Some(data_dir) = chatty_core::services::memory_service::memory_data_dir() {
                match chatty_core::services::MemoryService::open_or_create(&data_dir).await {
                    Ok(service) => {
                        cx.update(|cx| {
                            cx.set_global(service);
                            info!("Agent memory service initialized");
                        })
                        .map_err(|e| warn!(error = ?e, "Failed to set MemoryService global"))
                        .ok();
                    }
                    Err(e) => {
                        warn!(error = ?e, "Failed to initialize agent memory service");
                    }
                }
            } else {
                warn!("Could not determine data directory for agent memory");
            }
        } else {
            info!("Agent memory disabled by settings");
        }

        // Initialize embedding service for semantic memory search (if configured)
        let embedding_settings = cx
            .update(|cx| {
                cx.try_global::<settings::models::ExecutionSettingsModel>()
                    .map(|s| (s.embedding_enabled, s.embedding_provider.clone(), s.embedding_model.clone()))
            })
            .ok()
            .flatten();

        if let Some((true, Some(embed_provider_type), Some(embed_model))) = embedding_settings {
            let provider_config = cx
                .update(|cx| {
                    cx.try_global::<settings::models::ProviderModel>()
                        .and_then(|pm| {
                            pm.providers()
                                .iter()
                                .find(|p| p.provider_type == embed_provider_type)
                                .cloned()
                        })
                })
                .ok()
                .flatten();

            let api_key = provider_config.as_ref().and_then(|p| p.api_key.clone());
            let base_url = provider_config.as_ref().and_then(|p| p.base_url.clone());

            let is_azure_entra = embed_provider_type == settings::models::providers_store::ProviderType::AzureOpenAI
                && provider_config.as_ref().map(|p| p.azure_auth_method()) == Some(settings::models::providers_store::AzureAuthMethod::EntraId);

            let embed_svc = if is_azure_entra {
                chatty_core::services::embedding_service::try_create_azure_entra_embedding_service(
                    &embed_model,
                    base_url.as_deref(),
                )
                .await
            } else {
                chatty_core::services::embedding_service::try_create_embedding_service(
                    &embed_provider_type,
                    &embed_model,
                    api_key.as_deref(),
                    base_url.as_deref(),
                )
            };
            if let Some(embed_svc) = embed_svc {
                // Enable vector index on memory service
                let mem_svc = cx
                    .update(|cx| {
                        cx.try_global::<chatty_core::services::MemoryService>().cloned()
                    })
                    .ok()
                    .flatten();

                if let Some(ref mem_svc) = mem_svc {
                    if let Err(e) = mem_svc.enable_vec().await {
                        warn!(error = ?e, "Failed to enable vector index on memory service");
                    } else if let Err(e) = mem_svc.set_vec_model(&embed_svc.model_identifier()).await {
                        warn!(error = ?e, "Failed to set vector model — falling back to BM25-only");
                    } else {
                        info!(model = %embed_svc.model_identifier(), "Vector search enabled for memory");
                    }
                }

                cx.update(|cx| {
                    let skill_service = chatty_core::services::SkillService::new(Some(embed_svc.clone()));
                    cx.set_global(embed_svc);
                    cx.set_global(skill_service);
                })
                .map_err(|e| warn!(error = ?e, "Failed to set EmbeddingService and SkillService globals"))
                .ok();
            }
        }

        // Signal that memory init is done (success, failure, or disabled)
        let _ = memory_tx.send(true);
    })
    .detach();
}
