use crate::settings::controllers::execution_settings_controller;
use crate::settings::models::execution_settings::{ApprovalMode, ExecutionSettingsModel};
use gpui::{App, IntoElement, ParentElement, SharedString, Styled, div};
use gpui_component::{
    ActiveTheme,
    button::Button,
    menu::{DropdownMenu, PopupMenuItem},
    setting::{NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage},
};

pub fn execution_settings_page() -> SettingPage {
    SettingPage::new("Code Execution")
        .description("Configure code execution and filesystem access")
        .resettable(false)
        .groups(vec![
            SettingGroup::new()
                .title("Security Settings")
                .description(
                    "⚠️ Enabling code execution allows the AI to run shell commands. \
                     Commands will require approval based on your approval mode setting.",
                )
                .items(vec![
                    SettingItem::new(
                        "Enable Code Execution",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().enabled,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_execution(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description("Master toggle for bash shell command execution"),
                    SettingItem::new(
                        "Enable Terminal Access",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().terminal_access,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_terminal_access(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Let the agent read your own terminal (your tmux panes) with the \
                         read-only terminal_read tool, e.g. to ask \"what failed in my \
                         terminal?\". It sees whatever the pane shows, secrets included. \
                         Available only while a tmux server is running.",
                    ),
                    SettingItem::new(
                        "Enable Git Integration",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().git_enabled,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_git(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Git tools for repository operations (status, diff, log, branch, commit). \
                         Requires a workspace directory that is a git repository. Write operations \
                         (commit, branch) require user confirmation.",
                    ),
                    SettingItem::new(
                        "Enable Browser Tools",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().browser_enabled,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_browser(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Let the AI open pages in a real browser to check its own work: open a \
                         page, read it, take a screenshot. It opens only pages on this computer \
                         (local servers and files in the workspace) unless internet access is on \
                         in Settings → Internet; then it can open websites too, in a fresh \
                         browser that is not signed in anywhere. Needs a workspace folder. If \
                         Chrome, Chromium or Edge is not installed, the first use downloads Chrome \
                         (about 190 MB, once).",
                    ),
                    SettingItem::new(
                        "Allow Browser Access to Private Network",
                        SettingField::switch(
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>()
                                    .allow_private_network_access
                            },
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_allow_private_network_access(
                                    cx,
                                );
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Only matters when internet access is on: also let the browser open \
                         addresses on your own network (like 192.168.x.x), for example another \
                         computer at home. Off by default, so a website cannot use the AI to \
                         reach devices on your network.",
                    ),
                    SettingItem::new(
                        "Enable Code Execution Tool",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().execute_code_enabled,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_execute_code(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Let the AI run short pieces of code to calculate or check things. Python runs in a built-in sandbox; turn on Docker below for other languages and packages.",
                    ),
                    // Docker extends the code tool, so it reads as on only
                    // while the tool is on, and turning it on turns the tool on
                    // (AGE-2129: it showed on with the tool off).
                    SettingItem::new(
                        "Run Other Languages in Docker",
                        SettingField::switch(
                            |cx: &App| {
                                let settings = cx.global::<ExecutionSettingsModel>();
                                settings.execute_code_enabled
                                    && settings.docker_code_execution_enabled
                            },
                            |on: bool, cx: &mut App| {
                                let settings = cx.global::<ExecutionSettingsModel>();
                                let (tool, docker) = (
                                    settings.execute_code_enabled,
                                    settings.docker_code_execution_enabled,
                                );
                                if on && !tool {
                                    execution_settings_controller::toggle_execute_code(cx);
                                }
                                if on != docker {
                                    execution_settings_controller::toggle_docker_code_execution(cx);
                                }
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "Let the code tool run languages other than Python, and Python packages the built-in sandbox lacks, in isolated Docker containers. Needs Docker installed and running. Turning this on also turns on the code tool.",
                    ),
                    SettingItem::new(
                        "Docker Host",
                        SettingField::input(
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>()
                                    .docker_host
                                    .clone()
                                    .unwrap_or_default()
                                    .into()
                            },
                            |val: SharedString, cx: &mut App| {
                                let docker_host = if val.is_empty() {
                                    None
                                } else {
                                    Some(val.to_string())
                                };
                                execution_settings_controller::set_docker_host(docker_host, cx);
                            },
                        ),
                    )
                    .description(
                        "Custom Docker socket path or URI (e.g., /run/user/1000/docker.sock). \
                         Leave empty to auto-detect common locations.",
                    ),
                    SettingItem::new(
                        "Approval Mode",
                        SettingField::render(|_options, _window, cx| {
                            let current_mode = cx.global::<ExecutionSettingsModel>().approval_mode.clone();
                            let current_label = match current_mode {
                                ApprovalMode::AlwaysAsk => "Always Ask (Safest)",
                                ApprovalMode::AutoApproveSandboxed => "Auto-approve Sandboxed",
                                ApprovalMode::AutoApproveAll => "Auto-approve All (Dangerous)",
                            };

                            Button::new("approval-mode-dropdown")
                                .label(current_label)
                                .dropdown_caret(true)
                                .outline()
                                .w_full()
                                .dropdown_menu_with_anchor(
                                    gpui::Corner::BottomLeft,
                                    move |menu, _, _| {
                                        menu.item(
                                            PopupMenuItem::new("Always Ask (Safest)")
                                                .checked(matches!(
                                                    current_mode,
                                                    ApprovalMode::AlwaysAsk
                                                ))
                                                .on_click(|_, _, cx| {
                                                    execution_settings_controller::set_approval_mode(
                                                        ApprovalMode::AlwaysAsk,
                                                        cx,
                                                    );
                                                }),
                                        )
                                        .item(
                                            PopupMenuItem::new("Auto-approve Sandboxed")
                                                .checked(matches!(
                                                    current_mode,
                                                    ApprovalMode::AutoApproveSandboxed
                                                ))
                                                .on_click(|_, _, cx| {
                                                    execution_settings_controller::set_approval_mode(
                                                        ApprovalMode::AutoApproveSandboxed,
                                                        cx,
                                                    );
                                                }),
                                        )
                                        .item(
                                            PopupMenuItem::new("Auto-approve All (Dangerous)")
                                                .checked(matches!(
                                                    current_mode,
                                                    ApprovalMode::AutoApproveAll
                                                ))
                                                .on_click(|_, _, cx| {
                                                    execution_settings_controller::set_approval_mode(
                                                        ApprovalMode::AutoApproveAll,
                                                        cx,
                                                    );
                                                }),
                                        )
                                    },
                                )
                                .into_any_element()
                        }),
                    )
                    .description(
                        "How to handle command execution requests: \
                         Always Ask requires confirmation for every command. \
                         Auto-approve Sandboxed automatically allows safe commands. \
                         Auto-approve All runs all commands without asking (use with caution).",
                    ),
                ]),
            SettingGroup::new()
                .title("Filesystem Access")
                .description("Configure workspace directory for file read/write operations")
                .items(vec![
                    SettingItem::new(
                        "Workspace Directory",
                        SettingField::input(
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>()
                                    .workspace_dir
                                    .clone()
                                    .unwrap_or_default()
                                    .into()
                            },
                            |val: SharedString, cx: &mut App| {
                                let workspace_dir = if val.is_empty() {
                                    None
                                } else {
                                    Some(val.to_string())
                                };
                                execution_settings_controller::set_workspace_dir(workspace_dir, cx);
                            },
                        ),
                    )
                    .description("Optional directory path for file operations. Leave empty to disable filesystem tools."),
                ]),
            SettingGroup::new()
                .title("Agent Settings")
                .description("Configure agent behavior for multi-step interactions")
                .items(vec![
                    SettingItem::new(
                        "Max Agent Turns",
                        SettingField::number_input(
                            NumberFieldOptions {
                                min: 0.0,
                                max: 100.0,
                                ..Default::default()
                            },
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>().max_agent_turns as f64
                            },
                            |val: f64, cx: &mut App| {
                                execution_settings_controller::set_max_agent_turns(
                                    val.clamp(0.0, 100.0) as u32, cx,
                                );
                            },
                        )
                        .default_value(0.0),
                    )
                    .description(
                        "Maximum number of tool-call rounds the agent can perform per response; \
                         0 means no limit (stop a response at any time with Stop). \
                         Applies to all agentic interactions, including code execution and MCP tool calls.",
                    ),
                    SettingItem::new(
                        "Read messages while working",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().mid_turn_messages,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_mid_turn_messages(cx);
                            },
                        )
                        .default_value(true),
                    )
                    .description(
                        "A message you send while the agent is working reaches it after the \
                         step it is on, and it carries on with your message in mind. Off, \
                         your message waits until the whole reply is done.",
                    ),
                    SettingItem::new(
                        "Hand over all waiting messages at once",
                        SettingField::switch(
                            |cx: &App| cx.global::<ExecutionSettingsModel>().steer_all_at_once,
                            |_val: bool, cx: &mut App| {
                                execution_settings_controller::toggle_steer_all_at_once(cx);
                            },
                        )
                        .default_value(false),
                    )
                    .description(
                        "When several messages wait, give them to the agent together at its \
                         next step instead of one per step.",
                    ),
                ]),
            SettingGroup::new()
                .title("Execution Limits")
                .description("Resource limits for code execution")
                .items(vec![
                    SettingItem::new(
                        "Timeout (seconds)",
                        SettingField::number_input(
                            NumberFieldOptions {
                                min: 1.0,
                                max: 600.0,
                                ..Default::default()
                            },
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>().timeout_seconds as f64
                            },
                            |val: f64, cx: &mut App| {
                                execution_settings_controller::set_timeout_seconds(
                                    val as u32, cx,
                                );
                            },
                        )
                        .default_value(30.0),
                    )
                    .description("Maximum execution time for commands (1–600 seconds)"),
                    SettingItem::new(
                        "Max Output (KB)",
                        SettingField::number_input(
                            NumberFieldOptions {
                                min: 1.0,
                                max: 1024.0,
                                ..Default::default()
                            },
                            |cx: &App| {
                                cx.global::<ExecutionSettingsModel>().max_output_bytes as f64 / 1024.0
                            },
                            |val: f64, cx: &mut App| {
                                execution_settings_controller::set_max_output_bytes(
                                    (val * 1024.0) as usize, cx,
                                );
                            },
                        )
                        .default_value(50.0),
                    )
                    .description("Maximum output size to prevent memory exhaustion (1–1024 KB)"),
                    SettingItem::new(
                        "Network Isolation",
                        SettingField::render(|_options, _window, cx| {
                            let enabled = cx.global::<ExecutionSettingsModel>().network_isolation;
                            div()
                                .child(if enabled { "Enabled" } else { "Disabled" })
                                .text_color(cx.theme().muted_foreground)
                                .into_any_element()
                        }),
                    )
                    .description("Enable network isolation in sandbox (when available)"),
                ]),
        ])
}
