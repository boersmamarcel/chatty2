//! MCP, A2A agents, Hive settings and extensions.

use gpui::*;
use tracing::{error, info, warn};

use crate::chatty;
use crate::settings;
use chatty_core::MCP_UPDATE_SENDER;

pub(crate) fn listen_for_mcp_updates(cx: &mut App) {
    // Create MCP update channel and spawn listener that updates global + emits event
    let (mcp_tx, mut mcp_rx) =
        tokio::sync::mpsc::channel::<Vec<settings::models::mcp_store::McpServerConfig>>(64);
    MCP_UPDATE_SENDER
        .set(mcp_tx)
        .map_err(|_| warn!("MCP_UPDATE_SENDER already initialized"))
        .ok();

    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some(servers) = mcp_rx.recv().await {
            cx.update(|cx| {
                // Sync the tool-modified list into ExtensionsModel while
                // preserving non-MCP extensions.
                {
                    use chatty_core::settings::models::extensions_store::ExtensionsModel;
                    let ext_model = cx.global_mut::<ExtensionsModel>();
                    ext_model.apply_mcp_update(&servers);
                    let ext_clone = ext_model.clone();
                    let repo = chatty_core::extensions_repository();
                    cx.spawn(|_cx: &mut AsyncApp| async move {
                        if let Err(e) = repo.save(ext_clone).await {
                            tracing::error!(error = ?e, "Failed to sync MCP update to extensions");
                        }
                    })
                    .detach();
                }

                settings::models::AgentConfigNotifier::request_rebuild(cx);
            })
            .map_err(|e| warn!(error = ?e, "Failed to update MCP servers model"))
            .ok();
        }
    })
    .detach();
}

pub(crate) fn load_mcp_servers(cx: &mut App) {
    // Load MCP server configurations asynchronously without blocking startup
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::mcp_repository();
        match repo.load_all().await {
            Ok(servers) => {
                cx.update(|cx| {
                    info!("MCP server configurations loaded");

                    // Merge legacy MCP servers into ExtensionsModel so it
                    // reflects servers that were only in mcp_servers.json.
                    {
                        use chatty_core::settings::models::extensions_store::{
                            ExtensionKind, ExtensionSource, InstalledExtension,
                        };
                        let ext_model = cx.global_mut::<settings::models::ExtensionsModel>();
                        for server in &servers {
                            let ext_id = format!("mcp-{}", server.name);
                            if ext_model.find(&ext_id).is_none() {
                                ext_model.add(InstalledExtension {
                                    id: ext_id,
                                    display_name: server.name.clone(),
                                    description: String::new(),
                                    kind: ExtensionKind::McpServer(server.clone()),
                                    source: ExtensionSource::Custom,
                                    pricing_model: None,
                                    enabled: server.enabled,
                                });
                            }
                        }
                    }

                    // Inject the stored Hive JWT token into the "hive" MCP
                    // server config so authenticated tool calls work on
                    // startup without requiring an extra login.
                    let mut servers_clone = cx
                        .global::<settings::models::ExtensionsModel>()
                        .mcp_server_configs();
                    if let Some(token) = cx
                        .global::<chatty_core::settings::models::hive_settings::HiveSettingsModel>()
                        .token
                        .clone()
                        && let Some(hive_cfg) = servers_clone.iter_mut().find(|s| s.name == "hive")
                        && hive_cfg.api_key.as_ref().is_none_or(|k| k.is_empty())
                    {
                        hive_cfg.api_key = Some(token);
                        info!("Injected Hive token into MCP server config for startup");
                    }

                    // Connect to all enabled MCP servers and track auth status
                    let mcp_service = cx.global::<chatty::services::McpService>().clone();
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        let results = mcp_service.connect_all_with_status(servers_clone).await;

                        cx.update(|cx| {
                            use settings::models::mcp_store::McpAuthStatus;

                            // Derive status once per connection result and
                            // record it on ExtensionsModel.
                            let statuses: Vec<(String, McpAuthStatus)> = results
                                .into_iter()
                                .map(|(name, ok, err_msg)| {
                                    let status = if ok {
                                        McpAuthStatus::Authenticated
                                    } else if let Some(ref msg) = err_msg {
                                        if msg.contains("Auth required")
                                            || msg.contains("AuthRequired")
                                        {
                                            McpAuthStatus::NeedsAuth
                                        } else {
                                            McpAuthStatus::Failed(msg.clone())
                                        }
                                    } else {
                                        McpAuthStatus::Failed("Unknown error".to_string())
                                    };
                                    (name, status)
                                })
                                .collect();

                            let ext_model = cx.global_mut::<settings::models::ExtensionsModel>();
                            for (name, status) in statuses {
                                ext_model.set_mcp_auth_status(name, status);
                            }

                            cx.refresh_windows();
                        })
                        .map_err(|e| warn!(error = ?e, "Failed to update MCP auth statuses"))
                        .ok();
                    })
                    .detach();
                })
                .map_err(|e| warn!(error = ?e, "Failed to update global MCP servers after load"))
                .ok();
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load MCP server configurations");
            }
        }
    })
    .detach();
}

pub(crate) fn load_a2a_agents(cx: &mut App) {
    // Load A2A agent configurations asynchronously without blocking startup
    cx.spawn(async move |cx: &mut AsyncApp| {
        let repo = chatty_core::a2a_repository();
        match repo.load_all().await {
            Ok(agents) => {
                let names: Vec<String> = agents
                    .iter()
                    .filter(|a| a.enabled)
                    .map(|a| a.name.clone())
                    .collect();
                cx.update(|cx| {
                    info!(count = names.len(), "A2A agent configurations loaded");

                    // Merge legacy A2A agents into ExtensionsModel
                    {
                        use chatty_core::settings::models::extensions_store::{
                            ExtensionKind, ExtensionSource, InstalledExtension,
                        };
                        let ext_model = cx.global_mut::<settings::models::ExtensionsModel>();
                        for agent in &agents {
                            let ext_id = format!("a2a-{}", agent.name);
                            if ext_model.find(&ext_id).is_none() {
                                ext_model.add(InstalledExtension {
                                    id: ext_id,
                                    display_name: agent.name.clone(),
                                    description: String::new(),
                                    kind: ExtensionKind::A2aAgent(agent.clone()),
                                    source: ExtensionSource::Custom,
                                    pricing_model: None,
                                    enabled: agent.enabled,
                                });
                            }
                        }
                    }

                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to merge A2A agents into ExtensionsModel"))
                .ok();

                // Probe agent cards for all enabled agents in the background
                for name in names {
                    let ext_id = format!("a2a-{name}");
                    cx.update(|cx| {
                        settings::controllers::a2a_controller::probe_agent_card(ext_id, name, cx);
                    })
                    .map_err(|e| warn!(error = ?e, "Failed to probe A2A agent card"))
                    .ok();
                }
            }
            Err(e) => {
                warn!(error = ?e, "Failed to load A2A agent configurations");
            }
        }
    })
    .detach();
}

pub(crate) fn load_hive_and_extensions(cx: &mut App) {
    // Load Hive settings and extensions asynchronously
    cx.spawn(async move |cx: &mut AsyncApp| {
        let (hive_result, ext_result) = tokio::join!(
            chatty_core::hive_settings_repository().load(),
            chatty_core::extensions_repository().load(),
        );

        let mut loaded_hive = hive_result
            .map_err(|e| {
                // The repository now refuses to write the file (and so to
                // delete the sign-in it references) until it loads again.
                error!(error = %e, "Failed to load Hive settings, using defaults");
                let message = chatty_core::settings::repositories::secret_json_repository::unloaded_settings_notices().join("\n");
                cx.update(|cx| {
                    cx.global_mut::<settings::models::MarketplaceState>()
                        .set_error(message);
                })
                .map_err(|e| warn!(error = ?e, "Hive settings failed to load and the notice could not be shown"))
                .ok();
            })
            .ok();
        let mut loaded_ext = ext_result
            .map_err(|e| warn!(error = ?e, "Failed to load extensions, using defaults"))
            .ok();
        let mut save_backfilled_extensions = false;

        if let (Some(hive), Some(ext)) = (&loaded_hive, loaded_ext.as_mut()) {
            let missing_pricing_modules: Vec<String> = ext
                .extensions
                .iter()
                .filter_map(|installed| match (&installed.source, &installed.pricing_model) {
                    (
                        chatty_core::settings::models::extensions_store::ExtensionSource::Hive {
                            module_name,
                            ..
                        },
                        None,
                    ) => Some(module_name.clone()),
                    _ => None,
                })
                .collect();

            if !missing_pricing_modules.is_empty() {
                // Listing modules is public; no session exists yet, and
                // a second holder of the token pair must not refresh it.
                let client = chatty_core::hive::HiveRegistryClient::new(hive.registry_url());

                match client
                    .list_modules(&chatty_core::hive::models::ListParams {
                        page: Some(1),
                        per_page: Some(200),
                        ..Default::default()
                    })
                    .await
                {
                    Ok(list) => {
                        let mut updated = 0;
                        for installed in &mut ext.extensions {
                            let module_name = match &installed.source {
                                chatty_core::settings::models::extensions_store::ExtensionSource::Hive {
                                    module_name,
                                    ..
                                } if installed.pricing_model.is_none() => module_name,
                                _ => continue,
                            };

                            if let Some(module) =
                                list.items.iter().find(|module| module.name == *module_name)
                            {
                                installed.pricing_model = Some(module.pricing_model.clone());
                                updated += 1;
                            }
                        }

                        if updated > 0 {
                            info!(updated, "Backfilled extension pricing metadata from Hive");
                            save_backfilled_extensions = true;
                        }
                    }
                    Err(e) => {
                        warn!(error = ?e, "Failed to backfill extension pricing metadata");
                    }
                }
            }
        }

        if let Some(hive) = loaded_hive.take() {
            cx.update(|cx| {
                info!(
                    hive = %hive.hive_url,
                    logged_in = hive.token.is_some(),
                    "Hive settings loaded"
                );
                cx.set_global(hive);
            })
            .map_err(|e| warn!(error = ?e, "Failed to set Hive settings global"))
            .ok();
        }

        if let Some(ext) = loaded_ext.take() {
            let count = ext.extensions.len();
            if save_backfilled_extensions
                && let Err(e) = chatty_core::extensions_repository().save(ext.clone()).await
            {
                warn!(error = ?e, "Failed to persist backfilled extension pricing metadata");
            }
            cx.update(|cx| {
                info!(count, "Extensions loaded from disk");
                cx.set_global(ext);
                settings::models::AgentConfigNotifier::request_rebuild(cx);
            })
            .map_err(|e| warn!(error = ?e, "Failed to set Extensions global"))
            .ok();
        }

        // The Hive address is final now: start the one Hive session that
        // holds (and refreshes) the persisted token pair.
        cx.update(|cx| {
            settings::controllers::extensions_controller::install_hive_session(cx);
        })
        .map_err(|e| warn!(error = ?e, "Failed to start the Hive session"))
        .ok();

        // Ensure the built-in Hive MCP server extension exists, and seed
        // any curated external MCP catalog entries (e.g. Notion) that
        // haven't been added yet.
        cx.update(|cx| {
            let hive_added =
                settings::controllers::extensions_controller::ensure_default_hive_mcp(cx);
            let curated_added =
                settings::controllers::extensions_controller::ensure_curated_mcp_servers(cx);
            if hive_added || curated_added {
                // Persist the new extension and MCP server entries
                let ext_model = cx.global::<settings::models::ExtensionsModel>().clone();
                let mcp_servers = settings::controllers::extensions_controller::persisted_mcp_servers(cx);
                cx.spawn(|_cx: &mut AsyncApp| async move {
                    if let Err(e) = chatty_core::extensions_repository().save(ext_model).await {
                        warn!(error = ?e, "Failed to persist default Hive/curated MCP extensions");
                    }
                    if let Err(e) = chatty_core::mcp_repository().save_all(mcp_servers).await {
                        warn!(error = ?e, "Failed to persist default Hive/curated MCP servers");
                    }
                })
                .detach();
            }
        })
        .map_err(|e| warn!(error = ?e, "Failed to ensure default Hive/curated MCP extensions"))
        .ok();

        // Seed the curated catalog of well-known external MCP servers
        // (Hugging Face, Notion, Atlassian, …). Each entry is added
        // disabled so users opt in explicitly from the Extensions page.
        cx.update(|cx| {
            let mut ext_model = cx.global::<settings::models::ExtensionsModel>().clone();
            let mut mcp_servers = ext_model.mcp_server_configs();
            let added = chatty_core::curated_mcp::ensure_curated_mcp_servers(
                &mut ext_model,
                &mut mcp_servers,
            );
            if added {
                cx.set_global(ext_model.clone());
                let mcp_servers =
                    settings::controllers::extensions_controller::persisted_mcp_servers(cx);
                cx.spawn(|_cx: &mut AsyncApp| async move {
                    if let Err(e) = chatty_core::extensions_repository().save(ext_model).await {
                        warn!(error = ?e, "Failed to persist curated MCP extensions");
                    }
                    if let Err(e) = chatty_core::mcp_repository().save_all(mcp_servers).await {
                        warn!(error = ?e, "Failed to persist curated MCP servers");
                    }
                })
                .detach();
            }
        })
        .map_err(|e| warn!(error = ?e, "Failed to seed curated MCP catalog"))
        .ok();
    })
    .detach();
}
