//! Settings loads: general, providers/models/execution/search, training,
//! token tracking, user secrets and module settings.

use gpui::*;
use std::sync::atomic::Ordering;
use tracing::{debug, error, info, warn};

use crate::settings;
use crate::themes::apply_theme_from_settings;
use crate::{THEME_INIT_COMPLETE, with_chatty_app};

/// How long provider auto-discovery waits before reaching the network, so it
/// lands after boot rather than racing the conversation load that gates
/// "ready to chat" (AGE-163).
const BACKGROUND_DISCOVERY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

pub(crate) fn load_general_settings(cx: &mut App) {
    // Load general settings asynchronously without blocking startup
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::general_settings_repository();
        match repo.load().await {
            Ok(settings) => {
                cx.update(|cx| {
                    // Update global settings
                    cx.set_global(settings);

                    // Apply theme from loaded settings
                    apply_theme_from_settings(cx);

                    // Restore the sidebar's Chats/Files mode (AGE-480):
                    // it was built against the default (`Chats`) before
                    // this load landed, the same gap the theme restore
                    // above closes for the theme.
                    with_chatty_app(cx, |app, cx| {
                        app.sidebar_view.update(cx, |sidebar, cx| {
                            sidebar.apply_persisted_mode(cx);
                        });
                    });
                })
                .map_err(|e| warn!(error = ?e, "Failed to apply theme from loaded settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load general settings, using default settings");
                // Mark initialization complete even on error so the observer can save future changes
                THEME_INIT_COMPLETE.store(true, Ordering::SeqCst);
            }
        }
    })
    .detach();
}

pub(crate) fn load_providers_models_and_settings(cx: &mut App) {
    // Load providers, models, and execution settings concurrently (dependency tier 1).
    // Conversations depend on all three being loaded (dependency tier 2).
    // Using tokio::join! makes the dependency graph explicit and eliminates AtomicBool polling.
    cx.spawn(async move |cx: &mut AsyncApp| {
        // Run all three I/O operations in parallel before touching global state
        let (providers_result, models_result, exec_settings_result, search_settings_result) = tokio::join!(
            chatty_core::provider_repository().load_all(),
            chatty_core::models_repository().load_all(),
            chatty_core::execution_settings_repository().load(),
            chatty_core::search_settings_repository().load(),
        );

        // Apply providers result
        match providers_result {
            Ok(providers) => {
                cx.update(|cx| {
                    cx.update_global::<settings::models::ProviderModel, _>(|model, _cx| {
                        model.replace_all(providers);
                    });

                    // Ensure Ollama provider exists with default settings
                    let should_save = settings::providers::ensure_default_ollama_provider(cx);

                    // Save the updated providers if we added Ollama
                    if should_save {
                        let providers_to_save = cx
                            .global::<settings::models::ProviderModel>()
                            .providers()
                            .to_vec();
                        let repo_for_save = chatty_core::provider_repository();
                        cx.spawn(|_cx: &mut AsyncApp| async move {
                            if let Err(e) = repo_for_save.save_all(providers_to_save).await {
                                warn!(error = ?e, "Failed to persist default Ollama provider");
                            }
                        })
                        .detach();
                    }

                    info!("Providers loaded");

                    // Initialize Azure token cache if any providers use Entra ID
                    let needs_cache = cx
                        .global::<settings::models::ProviderModel>()
                        .providers()
                        .iter()
                        .any(|p| {
                            p.provider_type == settings::models::providers_store::ProviderType::AzureOpenAI
                                && p.azure_auth_method() == settings::models::providers_store::AzureAuthMethod::EntraId
                        });

                    if needs_cache {
                        tracing::info!("Pre-initializing Azure token cache");
                        cx.spawn(|_cx: &mut AsyncApp| async move {
                            if let Ok(cache) = chatty_core::auth::AzureTokenCache::new() {
                                // Pre-warm cache with initial token
                                if let Err(e) = cache.get_token().await {
                                    tracing::warn!(error = ?e, "Failed to pre-fetch Azure token");
                                } else {
                                    tracing::info!("Azure token cache pre-warmed successfully");
                                }

                                // Note: Cache is also lazily initialized in agent_factory.rs
                                // This pre-warming is just an optimization to avoid first-message delay
                            }
                        })
                        .detach();
                    }
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global providers after load"))
                .ok();
            }
            Err(e) => {
                error!(error = ?e, "Failed to load providers");
            }
        }

        // Apply models result (providers are now applied, so ProviderModel is up to date for Ollama URL)
        match models_result {
            Ok(models) => {
                cx.update(|cx| {
                    cx.update_global::<settings::models::ModelsModel, _>(|model, _cx| {
                        // Apply default capabilities for models that don't have them set
                        let models: Vec<_> = models
                            .into_iter()
                            .map(|mut m| {
                                if !m.supports_images && !m.supports_pdf {
                                    let (img, pdf) = m.provider_type.default_capabilities();
                                    m.supports_images = img;
                                    m.supports_pdf = pdf;
                                }
                                m
                            })
                            .collect();
                        model.replace_all(models);
                    });

                    // Emit ModelsReady event for subscribers
                    if let Some(notifier) = cx
                        .try_global::<settings::models::GlobalModelsNotifier>()
                        .and_then(|g| g.get())
                    {
                        notifier.update(cx, |_notifier, cx| {
                            cx.emit(settings::models::ModelsNotifierEvent::ModelsReady);
                        });
                    }
                    info!("Models loaded");

                    // Refresh the module runtime so the gateway gets a real
                    // PluginLlmProvider now that models/providers are available.
                    // The initial refresh_runtime() call at startup runs before
                    // providers finish loading asynchronously, which causes the
                    // gateway to use the noop provider.
                    settings::controllers::module_settings_controller::refresh_runtime(cx);

                    // Always attempt to auto-discover Ollama models on startup
                    debug!("Attempting Ollama model auto-discovery");

                    // Get Ollama base URL
                    let ollama_base_url = cx
                        .global::<settings::models::ProviderModel>()
                        .providers()
                        .iter()
                        .find(|p| {
                            matches!(
                                p.provider_type,
                                settings::models::providers_store::ProviderType::Ollama
                            )
                        })
                        .and_then(|p| p.base_url.clone())
                        .unwrap_or_else(|| "http://localhost:11434".to_string());

                    cx.spawn(async move |cx: &mut AsyncApp| {
                        // Let boot finish first. This request contends with the
                        // conversation load that gates "ready to chat", and when
                        // it wins that race a refused or slow Ollama costs the
                        // user ~380ms of extra startup for a discovery nobody is
                        // waiting on (AGE-163). Measured: boots split into a
                        // ~290ms mode and a ~680ms mode purely on who won.
                        tokio::time::sleep(BACKGROUND_DISCOVERY_DELAY).await;
                        settings::providers::sync_ollama_models(&ollama_base_url, cx)
                            .await
                            .map_err(|e| warn!(error = ?e, "Failed to sync Ollama models"))
                            .ok();
                    })
                    .detach();

                    // Always attempt to auto-sync curated OpenRouter models on startup
                    let openrouter_api_key = cx
                        .global::<settings::models::ProviderModel>()
                        .providers()
                        .iter()
                        .find(|p| {
                            matches!(
                                p.provider_type,
                                settings::models::providers_store::ProviderType::OpenRouter
                            )
                        })
                        .and_then(|p| p.api_key.clone());

                    if openrouter_api_key.is_some() {
                        debug!("Attempting OpenRouter curated-model sync");
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            settings::providers::openrouter::sync_openrouter_models(cx)
                                .await
                                .map_err(|e| warn!(error = ?e, "Failed to sync OpenRouter models"))
                                .ok();
                        })
                        .detach();
                    }

                    // Refresh all chat inputs with newly loaded models
                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to update models after load"))
                .ok();
            }
            Err(e) => {
                error!(error = ?e, "Failed to load models");
            }
        }

        // Apply execution settings result
        match exec_settings_result {
            Ok(settings) => {
                cx.update(|cx| {
                    info!(
                        enabled = settings.enabled,
                        workspace = ?settings.workspace_dir,
                        approval_mode = ?settings.approval_mode,
                        network_isolation = settings.network_isolation,
                        "Execution settings loaded from disk"
                    );
                    cx.set_global(settings);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global execution settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load execution settings, using defaults");
                // Defaults will be used (enabled=false); conversations will still load
            }
        }

        // Apply search settings result
        match search_settings_result {
            Ok(settings) => {
                cx.update(|cx| {
                    info!(
                        enabled = settings.enabled,
                        provider = ?settings.active_provider,
                        "Search settings loaded from disk"
                    );
                    cx.set_global(settings);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global search settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load search settings, using defaults");
            }
        }

        // All tier-1 loads complete; trigger conversation loading
        info!("Models, providers, and execution settings loaded, triggering conversation load");
        cx.update(|cx| {
            with_chatty_app(cx, |app, cx| {
                app.load_conversations_after_models_ready(cx);
            });
        })
        .map_err(|e| warn!(error = ?e, "Failed to trigger conversation load"))
        .ok();
    })
    .detach();
}

pub(crate) fn load_training_settings(cx: &mut App) {
    // Load training settings asynchronously (non-blocking, no dependencies)
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::training_settings_repository();
        match repo.load().await {
            Ok(settings) => {
                cx.update(|cx| {
                    info!(
                        atif_auto_export = settings.atif_auto_export,
                        "Training settings loaded from disk"
                    );
                    cx.set_global(settings);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global training settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load training settings, using defaults");
            }
        }
    })
    .detach();
}

pub(crate) fn load_token_tracking_settings(cx: &mut App) {
    // Load token tracking settings asynchronously (non-blocking, no dependencies)
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::token_tracking_repository();
        match repo.load().await {
            Ok(settings) => {
                cx.update(|cx| {
                    info!(
                        critical_threshold = settings.critical_threshold,
                        "Token tracking settings loaded from disk"
                    );
                    cx.set_global(settings);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global token tracking settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load token tracking settings, using defaults");
            }
        }
    })
    .detach();
}

pub(crate) fn load_user_secrets(cx: &mut App) {
    // Load user secrets asynchronously
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::user_secrets_repository();
        match repo.load().await {
            Ok(secrets) => {
                let count = secrets.secrets.len();
                cx.update(|cx| {
                    info!(count, "User secrets loaded from disk");
                    cx.set_global(secrets);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global user secrets"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load user secrets, using defaults");
            }
        }
    })
    .detach();
}

pub(crate) fn load_module_settings(cx: &mut App) {
    // Load module settings asynchronously
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::module_settings_repository();
        match repo.load().await {
            Ok(settings) => {
                cx.update(|cx| {
                    info!(
                        enabled = settings.enabled,
                        dir = %settings.module_dir,
                        "Module settings loaded from disk"
                    );
                    cx.set_global(settings);
                    settings::controllers::module_settings_controller::refresh_runtime(cx);
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global module settings"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load module settings, using defaults");
                // Still scan, on the defaults already in the global: this is
                // the one path that would otherwise never call refresh_runtime
                // now that the startup call is gone.
                cx.update(settings::controllers::module_settings_controller::refresh_runtime)
                    .map_err(|e| warn!(error = ?e, "Failed to scan modules with default settings"))
                    .ok();
            }
        }
    })
    .detach();
}
