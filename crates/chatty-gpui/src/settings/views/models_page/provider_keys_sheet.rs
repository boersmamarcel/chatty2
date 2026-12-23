//! "Provider keys" — one sheet for every provider's credentials.
//!
//! Replaces the old Providers page: each provider is a row with its status,
//! its masked credential and a Test button. Azure's extra fields expand in
//! the row being edited rather than living on a page of their own.

use super::*;
use crate::settings::controllers::providers_controller;
use crate::settings::models::providers_store::AzureAuthMethod;
use chatty_core::settings::providers::ollama::discovery::discover_ollama_models;
use chatty_core::settings::providers::openrouter::discovery::verify_openrouter_key;
use gpui::AsyncApp;
use std::cell::RefCell;
use std::rc::Rc;

/// The outcome of pressing Test on a provider row.
#[derive(Clone, PartialEq, Eq)]
enum TestState {
    Testing,
    Ok(String),
    Failed(String),
}

/// Record the latest Test result for a provider, replacing any earlier one.
fn set_test_state(
    states: &Rc<RefCell<Vec<(ProviderType, TestState)>>>,
    provider_type: ProviderType,
    state: TestState,
) {
    let mut states = states.borrow_mut();
    states.retain(|(p, _)| p != &provider_type);
    states.push((provider_type, state));
}

/// A small "where do I get this" link under a provider row.
fn guide_link(id: &'static str, label: &'static str, url: &'static str) -> Button {
    Button::new(id)
        .label(label)
        .xsmall()
        .ghost()
        .on_click(move |_, _, cx| cx.open_url(url))
}

fn azure_field(
    cx: &App,
    read: impl Fn(&crate::settings::models::providers_store::ProviderConfig) -> Option<String>,
) -> String {
    cx.global::<ProviderModel>()
        .providers()
        .iter()
        .find(|p| p.provider_type == ProviderType::AzureOpenAI)
        .and_then(read)
        .unwrap_or_default()
}

/// What the Azure "Connect" button does, decided from what is typed.
enum AzureConnectPlan {
    /// A stored connection is being blanked: clear it. Holds the message to show.
    Disconnect(String),
    /// Something is missing; nothing is saved. Holds the message to show.
    Missing(String),
    /// Save the connection only. Holds the message to show.
    ConnectOnly(String),
    /// Save the connection and add this deployment as a model.
    ConnectAndAdd {
        model: Box<ModelConfig>,
        note: String,
    },
}

/// Decide what the Azure "Connect" button does. Pure: no globals, no I/O.
fn plan_azure_connect(
    key: &str,
    endpoint: &str,
    deployment: &str,
    uses_entra_id: bool,
    already_stored: bool,
    models: &[ModelConfig],
) -> AzureConnectPlan {
    let key_missing = key.trim().is_empty() && !uses_entra_id;
    if already_stored && (endpoint.trim().is_empty() || key_missing) {
        return AzureConnectPlan::Disconnect("Azure disconnected".to_string());
    }
    if endpoint.trim().is_empty() {
        return AzureConnectPlan::Missing("Endpoint URL is missing".to_string());
    }
    if key.trim().is_empty() && !uses_entra_id {
        return AzureConnectPlan::Missing("API key is missing (or turn on Entra ID)".to_string());
    }
    let deployment = deployment.trim();
    if deployment.is_empty() {
        return AzureConnectPlan::ConnectOnly(
            "Connected · add a deployment name to use a model".to_string(),
        );
    }
    let exists = models.iter().any(|m| {
        m.provider_type == ProviderType::AzureOpenAI
            && m.model_identifier.trim().eq_ignore_ascii_case(deployment)
    });
    if exists {
        return AzureConnectPlan::ConnectOnly(format!(
            "Connected · {deployment} was already in your list"
        ));
    }
    AzureConnectPlan::ConnectAndAdd {
        model: Box::new(ModelConfig::new(
            uuid::Uuid::new_v4().to_string(),
            deployment.to_string(),
            ProviderType::AzureOpenAI,
            deployment.to_string(),
        )),
        note: format!("Connected · added {deployment}"),
    }
}

/// The header line of a provider row: status dot, name, status text.
fn row_header(
    colors: RosterColors,
    name: &'static str,
    dot: Hsla,
    status: String,
) -> impl IntoElement {
    h_flex()
        .gap_2()
        .items_center()
        .child(div().size(px(7.)).rounded_full().bg(dot))
        .child(div().flex_1().text_sm().text_color(colors.fg).child(name))
        .child(div().text_xs().text_color(colors.muted_fg).child(status))
}

/// The Test result line under a row.
fn note_line(color: Hsla, msg: String) -> impl IntoElement {
    div().text_xs().text_color(color).child(msg)
}

fn render_openrouter_row(
    openrouter_key: &Entity<InputState>,
    test_state: &Rc<RefCell<Vec<(ProviderType, TestState)>>>,
    colors: RosterColors,
    (dot, status): (Hsla, String),
    note: Option<(Hsla, String)>,
) -> impl IntoElement {
    v_flex()
        .px_4()
        .py_3()
        .gap_2()
        .border_b_1()
        .border_color(colors.border)
        .child(row_header(colors, "OpenRouter", dot, status))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(openrouter_key).small().mask_toggle()),
                )
                .child({
                    let openrouter_key = openrouter_key.clone();
                    Button::new("save-openrouter")
                        .label("Save")
                        .small()
                        .outline()
                        .on_click(move |_, _, cx| {
                            let key = openrouter_key.read(cx).value().to_string();
                            let has_key = !key.trim().is_empty();
                            providers_controller::update_or_create_provider(
                                cx,
                                ProviderType::OpenRouter,
                                key,
                            );
                            // Boot only syncs when a key is already
                            // saved: without this a first key showed
                            // no models until the next launch.
                            if has_key {
                                cx.spawn(async move |cx: &mut AsyncApp| {
                                    crate::settings::providers::openrouter::sync_openrouter_models(cx)
                                        .await
                                        .map_err(|e| tracing::warn!(error = ?e, "OpenRouter sync after saving a key failed"))
                                        .ok();
                                })
                                .detach();
                            }
                        })
                })
                .child({
                    let openrouter_key = openrouter_key.clone();
                    let test_state = test_state.clone();
                    Button::new("test-openrouter")
                        .label("Test")
                        .small()
                        .outline()
                        .on_click(move |_, _, cx| {
                            let key = openrouter_key.read(cx).value().to_string();
                            set_test_state(
                                &test_state,
                                ProviderType::OpenRouter,
                                TestState::Testing,
                            );
                            cx.refresh_windows();

                            let test_state = test_state.clone();
                            cx.spawn(async move |cx: &mut AsyncApp| {
                                let result = verify_openrouter_key(&key).await;
                                set_test_state(
                                    &test_state,
                                    ProviderType::OpenRouter,
                                    match result {
                                        Ok(()) => TestState::Ok("Key verified".to_string()),
                                        Err(e) => TestState::Failed(e.to_string()),
                                    },
                                );
                                cx.update(|cx| cx.refresh_windows()).map_err(|e| tracing::debug!(error = ?e, "Provider keys sheet closed before it refreshed")).ok();
                            })
                            .detach();
                        })
                }),
        )
        .when_some(note, |this, (color, msg)| this.child(note_line(color, msg)))
        .child(h_flex().child(guide_link(
            "openrouter-get-key",
            "No key yet? Create one at openrouter.ai ↗",
            "https://openrouter.ai/settings/keys",
        )))
}

fn render_ollama_row(
    ollama_url: &Entity<InputState>,
    test_state: &Rc<RefCell<Vec<(ProviderType, TestState)>>>,
    colors: RosterColors,
    (dot, status): (Hsla, String),
    note: Option<(Hsla, String)>,
) -> impl IntoElement {
    v_flex()
        .px_4()
        .py_3()
        .gap_2()
        .border_b_1()
        .border_color(colors.border)
        .child(row_header(colors, "Ollama", dot, status))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().child(Input::new(ollama_url).small()))
                .child({
                    let ollama_url = ollama_url.clone();
                    Button::new("save-ollama")
                        .label("Save")
                        .small()
                        .outline()
                        .on_click(move |_, _, cx| {
                            let url = ollama_url.read(cx).value().to_string();
                            providers_controller::update_or_create_ollama(cx, url);
                            crate::settings::providers::resync_ollama_models(cx);
                        })
                })
                .child({
                    let ollama_url = ollama_url.clone();
                    let test_state = test_state.clone();
                    Button::new("test-ollama")
                        .label("Test")
                        .small()
                        .outline()
                        .on_click(move |_, _, cx| {
                            let url = ollama_url.read(cx).value().to_string();
                            set_test_state(&test_state, ProviderType::Ollama, TestState::Testing);
                            cx.refresh_windows();

                            let test_state = test_state.clone();
                            cx.spawn(async move |cx: &mut AsyncApp| {
                                let result = discover_ollama_models(&url).await;
                                set_test_state(
                                    &test_state,
                                    ProviderType::Ollama,
                                    match result {
                                        Ok(models) => {
                                            TestState::Ok(format!("Running · {} models", models.len()))
                                        }
                                        Err(e) => TestState::Failed(e.to_string()),
                                    },
                                );
                                cx.update(|cx| cx.refresh_windows()).map_err(|e| tracing::debug!(error = ?e, "Provider keys sheet closed before it refreshed")).ok();
                            })
                            .detach();
                        })
                }),
        )
        .when_some(note, |this, (color, msg)| this.child(note_line(color, msg)))
        .child(
            div()
                .text_xs()
                .text_color(colors.muted_fg)
                .child("No key needed — a local instance is detected automatically."),
        )
        .child(h_flex().child(guide_link(
            "ollama-download",
            "Not installed? Download Ollama ↗",
            "https://ollama.com/download",
        )))
}

/// The three inputs of the Azure row.
struct AzureInputs {
    key: Entity<InputState>,
    endpoint: Entity<InputState>,
    deployment: Entity<InputState>,
}

/// What the Azure row shows, resolved by the dialog on each render.
struct AzureRowView {
    status: (Hsla, String),
    status_color: Hsla,
    uses_entra_id: bool,
    note: Option<(Hsla, String)>,
}

/// Decide and carry out what the Azure "Connect" button does.
fn run_azure_connect(
    cx: &mut App,
    key: String,
    endpoint: String,
    deployment: String,
    uses_entra_id: bool,
) -> TestState {
    let already_stored = cx
        .global::<ProviderModel>()
        .providers()
        .iter()
        .any(|p| p.provider_type == ProviderType::AzureOpenAI);
    let plan = plan_azure_connect(
        &key,
        &endpoint,
        &deployment,
        uses_entra_id,
        already_stored,
        cx.global::<ModelsModel>().models(),
    );
    match plan {
        AzureConnectPlan::Missing(msg) => TestState::Failed(msg),
        AzureConnectPlan::Disconnect(note) => {
            providers_controller::update_or_create_azure(cx, key, endpoint);
            TestState::Ok(note)
        }
        AzureConnectPlan::ConnectOnly(note) => {
            providers_controller::update_or_create_azure(cx, key, endpoint);
            TestState::Ok(note)
        }
        AzureConnectPlan::ConnectAndAdd { model, note } => {
            providers_controller::update_or_create_azure(cx, key, endpoint);
            models_controller::create_model(*model, cx);
            TestState::Ok(note)
        }
    }
}

/// The Azure "Connect" button: saves the connection and adds the deployment.
fn azure_connect_button(
    inputs: &AzureInputs,
    test_state: &Rc<RefCell<Vec<(ProviderType, TestState)>>>,
    uses_entra_id: bool,
) -> Button {
    let azure_key = inputs.key.clone();
    let azure_endpoint = inputs.endpoint.clone();
    let azure_deployment = inputs.deployment.clone();
    let test_state = test_state.clone();
    Button::new("azure-connect")
        .label("Connect")
        .small()
        .primary()
        .on_click(move |_, _, cx| {
            let key = azure_key.read(cx).value().to_string();
            let endpoint = azure_endpoint.read(cx).value().to_string();
            let deployment = azure_deployment.read(cx).value().to_string();
            let state = run_azure_connect(cx, key, endpoint, deployment, uses_entra_id);
            set_test_state(&test_state, ProviderType::AzureOpenAI, state);
            cx.refresh_windows();
        })
}

fn render_azure_row(
    inputs: &AzureInputs,
    expanded: &Rc<RefCell<Option<ProviderType>>>,
    test_state: &Rc<RefCell<Vec<(ProviderType, TestState)>>>,
    colors: RosterColors,
    view: AzureRowView,
) -> impl IntoElement {
    let AzureRowView {
        status: (dot, status),
        status_color,
        uses_entra_id,
        note,
    } = view;
    let azure_expanded = expanded.borrow().as_ref() == Some(&ProviderType::AzureOpenAI);
    let expanded_for_click = expanded.clone();

    v_flex()
        .px_4()
        .py_3()
        .gap_2()
        .when(azure_expanded, |this| this.bg(colors.accent_bg))
        .child(
            h_flex()
                .id("azure-row-header")
                .gap_2()
                .items_center()
                .cursor_pointer()
                .child(div().size(px(7.)).rounded_full().bg(dot))
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .text_color(colors.fg)
                        .child("Azure OpenAI"),
                )
                .child(div().text_xs().text_color(status_color).child(status))
                .child(
                    Icon::new(if azure_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_3()
                    .text_color(colors.muted_fg),
                )
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    let mut slot = expanded_for_click.borrow_mut();
                    *slot = if slot.as_ref() == Some(&ProviderType::AzureOpenAI) {
                        None
                    } else {
                        Some(ProviderType::AzureOpenAI)
                    };
                    drop(slot);
                    cx.refresh_windows();
                }),
        )
        .when(azure_expanded, |this| {
            this.child(
                v_flex()
                    .gap_3()
                    .pt_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex()
                                    .child(div().text_sm().child("Use Entra ID instead of a key"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_fg)
                                            .child("Authenticate with your Azure AD account"),
                                    ),
                            )
                            .child(
                                Button::new("azure-entra-toggle")
                                    .label(if uses_entra_id { "On" } else { "Off" })
                                    .small()
                                    .when(uses_entra_id, |b| b.primary())
                                    .when(!uses_entra_id, |b| b.outline())
                                    .on_click(move |_, _, cx| {
                                        providers_controller::update_azure_auth_method(
                                            cx,
                                            !uses_entra_id,
                                        );
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_fg)
                                            .child("API key"),
                                    )
                                    .child(Input::new(&inputs.key).small().mask_toggle()),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_fg)
                                            .child("Endpoint URL"),
                                    )
                                    .child(Input::new(&inputs.endpoint).small()),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_end()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_fg)
                                            .child("Deployment name"),
                                    )
                                    .child(Input::new(&inputs.deployment).small()),
                            )
                            .child(azure_connect_button(inputs, test_state, uses_entra_id)),
                    )
                    .when_some(note, |this, (color, msg)| this.child(note_line(color, msg)))
                    .child(h_flex().child(guide_link(
                        "azure-setup-guide",
                        "How to create a resource and find its key ↗",
                        "https://learn.microsoft.com/en-us/azure/foundry-classic/openai/how-to/create-resource",
                    ))),
            )
        })
}

impl ModelsListView {
    pub(super) fn show_provider_keys_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        trace!("Opening Provider keys sheet");

        // Which row is expanded for editing, and the last Test result per provider.
        let expanded: Rc<RefCell<Option<ProviderType>>> = Rc::new(RefCell::new(None));
        let test_state: Rc<RefCell<Vec<(ProviderType, TestState)>>> =
            Rc::new(RefCell::new(Vec::new()));

        let openrouter_key = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder("sk-or-…")
                .masked(true);
            let current = cx_provider_key(cx, &ProviderType::OpenRouter);
            state.set_value(current, window, cx);
            state
        });
        let ollama_url = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("http://localhost:11434");
            let current = cx
                .global::<ProviderModel>()
                .providers()
                .iter()
                .find(|p| p.provider_type == ProviderType::Ollama)
                .and_then(|p| p.base_url.clone())
                .unwrap_or_else(|| "http://localhost:11434".to_string());
            state.set_value(current, window, cx);
            state
        });
        let azure_key = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder("Paste key")
                .masked(true);
            let current = azure_field(cx, |p| p.api_key.clone());
            state.set_value(current, window, cx);
            state
        });
        let azure_endpoint = cx.new(|cx| {
            let mut state =
                InputState::new(window, cx).placeholder("https://my-resource.openai.azure.com");
            let current = azure_field(cx, |p| p.base_url.clone());
            state.set_value(current, window, cx);
            state
        });
        let azure_deployment = cx.new(|cx| InputState::new(window, cx).placeholder("gpt-5-chat"));
        let azure_inputs = AzureInputs {
            key: azure_key,
            endpoint: azure_endpoint,
            deployment: azure_deployment,
        };

        window.open_dialog(cx, move |dialog, _window, cx| {
            let colors = RosterColors::of(cx);

            let configured: Vec<ProviderType> = cx
                .global::<ProviderModel>()
                .configured_providers()
                .map(|p| p.provider_type.clone())
                .collect();
            let models = cx.global::<ModelsModel>().models();
            let uses_entra_id = cx
                .global::<ProviderModel>()
                .providers()
                .iter()
                .find(|p| p.provider_type == ProviderType::AzureOpenAI)
                .map(|p| p.azure_auth_method() == AzureAuthMethod::EntraId)
                .unwrap_or(false);

            let status_line = |provider_type: &ProviderType| -> (gpui::Hsla, String) {
                let count = models
                    .iter()
                    .filter(|m| &m.provider_type == provider_type)
                    .count();
                if configured.contains(provider_type) {
                    (colors.success, format!("Connected · {count} models"))
                } else {
                    (
                        colors.warning,
                        "Key missing — models hidden until connected".to_string(),
                    )
                }
            };

            let test_label = |provider_type: &ProviderType| -> Option<(gpui::Hsla, String)> {
                test_state
                    .borrow()
                    .iter()
                    .find(|(p, _)| p == provider_type)
                    .map(|(_, state)| match state {
                        TestState::Testing => (colors.muted_fg, "Testing…".to_string()),
                        TestState::Ok(msg) => (colors.success, msg.clone()),
                        TestState::Failed(msg) => (colors.danger, msg.clone()),
                    })
            };

            let azure_view = AzureRowView {
                status: status_line(&ProviderType::AzureOpenAI),
                status_color: if configured.contains(&ProviderType::AzureOpenAI) {
                    colors.muted_fg
                } else {
                    colors.warning
                },
                uses_entra_id,
                note: test_label(&ProviderType::AzureOpenAI),
            };

            dialog
                .title("Provider keys")
                .overlay(true)
                .keyboard(true)
                .close_button(true)
                .overlay_closable(true)
                .w(px(660.))
                .child(
                    v_flex()
                        .child(
                            div()
                                .px_4()
                                .pb_3()
                                .text_xs()
                                .text_color(colors.muted_fg)
                                .child("Stored with your app settings, not in your project files"),
                        )
                        .child(render_openrouter_row(
                            &openrouter_key,
                            &test_state,
                            colors,
                            status_line(&ProviderType::OpenRouter),
                            test_label(&ProviderType::OpenRouter),
                        ))
                        .child(render_ollama_row(
                            &ollama_url,
                            &test_state,
                            colors,
                            status_line(&ProviderType::Ollama),
                            test_label(&ProviderType::Ollama),
                        ))
                        .child(render_azure_row(
                            &azure_inputs,
                            &expanded,
                            &test_state,
                            colors,
                            azure_view,
                        ))
                        // ── Footer ────────────────────────────────────────
                        .child(
                            h_flex()
                                .px_4()
                                .py_3()
                                .gap_3()
                                .items_center()
                                .border_t_1()
                                .border_color(colors.border)
                                .child(div().flex_1().text_xs().text_color(colors.muted_fg).child(
                                    "Removing a key hides its models but keeps their settings.",
                                ))
                                .child(
                                    Button::new("provider-keys-done")
                                        .label("Done")
                                        .small()
                                        .primary()
                                        .on_click(|_, window, cx| {
                                            window.close_dialog(cx);
                                        }),
                                ),
                        ),
                )
        });
    }
}

fn cx_provider_key(cx: &App, provider_type: &ProviderType) -> String {
    cx.global::<ProviderModel>()
        .providers()
        .iter()
        .find(|p| &p.provider_type == provider_type)
        .and_then(|p| p.api_key.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: ProviderType, identifier: &str) -> ModelConfig {
        ModelConfig::new(
            "id".to_string(),
            identifier.to_string(),
            provider,
            identifier.to_string(),
        )
    }

    #[test]
    fn blanking_a_stored_azure_connection_plans_a_disconnect() {
        assert!(matches!(
            plan_azure_connect("", "", "", false, true, &[]),
            AzureConnectPlan::Disconnect(_)
        ));
        assert_eq!(
            missing(plan_azure_connect("", "", "", false, false, &[])),
            "Endpoint URL is missing"
        );
    }

    #[gpui::test]
    fn disconnect_clears_the_stored_azure_key_and_endpoint(cx: &mut gpui::TestAppContext) {
        use crate::settings::models::providers_store::ProviderConfig;
        cx.update(|cx| {
            let mut azure = ProviderConfig::new("Azure".to_string(), ProviderType::AzureOpenAI);
            azure.api_key = Some("k".to_string());
            azure.base_url = Some("https://x".to_string());
            let mut providers = ProviderModel::new();
            providers.add_provider(azure);
            cx.set_global(providers);
            cx.set_global(ModelsModel::new());
            let state = run_azure_connect(cx, String::new(), String::new(), String::new(), false);
            assert!(matches!(state, TestState::Ok(_)));
            let azure = cx
                .global::<ProviderModel>()
                .providers()
                .iter()
                .find(|p| p.provider_type == ProviderType::AzureOpenAI)
                .unwrap();
            assert_eq!(azure.api_key, None);
            assert_eq!(azure.base_url, None);
        });
    }

    fn missing(plan: AzureConnectPlan) -> String {
        match plan {
            AzureConnectPlan::Missing(m) => m,
            _ => panic!("expected Missing"),
        }
    }

    #[test]
    fn endpoint_missing() {
        let m = missing(plan_azure_connect("k", "  ", "gpt", false, false, &[]));
        assert!(m.contains("Endpoint"));
    }

    #[test]
    fn key_missing() {
        let m = missing(plan_azure_connect(
            "",
            "https://x",
            "gpt",
            false,
            false,
            &[],
        ));
        assert!(m.contains("API key"));
    }

    #[test]
    fn key_missing_with_entra_id_is_fine() {
        assert!(matches!(
            plan_azure_connect("", "https://x", "gpt", true, false, &[]),
            AzureConnectPlan::ConnectAndAdd { .. }
        ));
    }

    #[test]
    fn no_deployment_name_connects_only() {
        match plan_azure_connect("k", "https://x", "  ", false, false, &[]) {
            AzureConnectPlan::ConnectOnly(n) => assert!(n.contains("add a deployment name")),
            _ => panic!("expected ConnectOnly"),
        }
    }

    #[test]
    fn new_deployment_is_added() {
        match plan_azure_connect("k", "https://x", " gpt-5 ", false, false, &[]) {
            AzureConnectPlan::ConnectAndAdd { model, note } => {
                assert_eq!(model.name, "gpt-5");
                assert_eq!(model.model_identifier, "gpt-5");
                assert_eq!(model.provider_type, ProviderType::AzureOpenAI);
                assert_eq!(note, "Connected · added gpt-5");
            }
            _ => panic!("expected ConnectAndAdd"),
        }
    }

    #[test]
    fn existing_deployment_with_other_capitals_is_not_added() {
        let models = [model(ProviderType::AzureOpenAI, "GPT-5")];
        match plan_azure_connect("k", "https://x", "gpt-5", false, false, &models) {
            AzureConnectPlan::ConnectOnly(n) => assert!(n.contains("already in your list")),
            _ => panic!("expected ConnectOnly"),
        }
    }

    #[test]
    fn same_identifier_under_another_provider_does_not_count() {
        let models = [model(ProviderType::OpenRouter, "gpt-5")];
        assert!(matches!(
            plan_azure_connect("k", "https://x", "gpt-5", false, false, &models),
            AzureConnectPlan::ConnectAndAdd { .. }
        ));
    }
}
