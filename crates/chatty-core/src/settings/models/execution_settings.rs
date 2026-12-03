use crate::settings::models::providers_store::ProviderType;
use serde::{Deserialize, Serialize};

/// Approval mode for code execution requests
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum ApprovalMode {
    /// Require approval for all commands (default, most secure)
    #[default]
    #[serde(alias = "always_ask")]
    AlwaysAsk,
    /// Auto-approve sandboxed commands, ask for unsandboxed
    #[serde(alias = "auto_approve_sandboxed")]
    AutoApproveSandboxed,
    /// Auto-approve all commands (dangerous, opt-in only)
    #[serde(alias = "auto_approve_all")]
    AutoApproveAll,
}

/// How an agent's tools are offered to the model.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolLoading {
    /// Every tool the settings allow, on every request.
    #[default]
    All,
    /// A small core of tools, plus groups the model loads with `load_tools`
    /// when the task needs them (`agent_factory::tool_loading`).
    Dynamic,
}

impl ToolLoading {
    fn is_all(&self) -> bool {
        *self == Self::All
    }
}

impl std::str::FromStr for ToolLoading {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "dynamic" => Ok(Self::Dynamic),
            other => Err(format!(
                "unknown tool loading `{other}` (valid: all, dynamic)"
            )),
        }
    }
}

/// What a run may do on a granted site (ADR-0108).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SiteMode {
    /// Clicks and typing run, but every non-GET request to the site is
    /// refused: nothing is sent.
    Look,
    /// Risky controls and risky requests need a person's OK (the default).
    #[default]
    AskRisky,
    /// No checks inside the origin.
    Any,
}

/// One site the run may act on without asking (ADR-0105): an exact origin
/// (scheme, host, port) and the mode that holds there. A bare string in the
/// settings file is an origin with the default mode.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ActOnSite {
    pub origin: String,
    #[serde(default)]
    pub mode: SiteMode,
}

impl<'de> Deserialize<'de> for ActOnSite {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Origin(String),
            Full {
                origin: String,
                #[serde(default)]
                mode: SiteMode,
            },
        }
        Ok(match Repr::deserialize(d)? {
            Repr::Origin(origin) => ActOnSite {
                origin,
                mode: SiteMode::default(),
            },
            Repr::Full { origin, mode } => ActOnSite { origin, mode },
        })
    }
}

/// A saved login for one origin (ADR-0106): Playwright's `storage_state`
/// shape (`cookies[]`, `origins[].localStorage[]`). It is a secret: `Debug`
/// never shows it, and nothing returns it in a tool result, log or trace.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedSession {
    pub origin: String,
    pub storage_state: serde_json::Value,
}

impl std::fmt::Debug for SavedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedSession")
            .field("origin", &self.origin)
            .field("storage_state", &"<redacted>")
            .finish()
    }
}

/// Settings for code execution tool
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecutionSettingsModel {
    /// Master toggle for code execution feature
    pub enabled: bool,
    /// Approval behavior for command execution
    pub approval_mode: ApprovalMode,
    /// Working directory for commands (None = current directory)
    pub workspace_dir: Option<String>,
    /// Enable filesystem read tools (requires workspace_dir to be set)
    #[serde(default = "default_true")]
    pub filesystem_read_enabled: bool,
    /// Enable filesystem write tools (requires workspace_dir to be set)
    #[serde(default = "default_true")]
    pub filesystem_write_enabled: bool,
    /// Enable the built-in fetch tool, which allows the LLM to make read-only HTTP GET requests.
    /// Zero-configuration web access without requiring an MCP fetch server.
    #[serde(default = "default_true")]
    pub fetch_enabled: bool,
    /// Enable git integration tools (status, diff, log, branch, commit).
    /// Requires workspace_dir to be set and the workspace to be a git repository.
    #[serde(default)]
    pub git_enabled: bool,
    /// Expose the built-in browser tools (navigate, snapshot, screenshot,
    /// console, network, resize) to the model.
    ///
    /// Requires workspace_dir to be set — screenshots and console dumps are
    /// written there. Opt-in: the first use downloads a pinned Chrome build if
    /// no suitable system Chrome is installed.
    #[serde(default)]
    pub browser_enabled: bool,
    /// Launch Chrome with `--no-sandbox --disable-dev-shm-usage` (AGE-1912).
    /// For a hosted guest: the VM is the sandbox, and Chrome's own sandbox may
    /// not start under `no_new_privs`. Off by default.
    #[serde(default)]
    pub browser_no_sandbox: bool,
    /// Route every non-loopback browser request through this upstream HTTP
    /// proxy (e.g. `http://172.16.0.1:8090`) instead of resolving names
    /// locally (AGE-1912). The address policy is then the upstream's job.
    #[serde(default)]
    pub browser_upstream_proxy: Option<String>,
    /// Bearer token sent to the upstream proxy as `Proxy-Authorization`.
    /// Never logged.
    #[serde(default)]
    pub browser_upstream_token: Option<String>,
    /// Write the browser session as a HAR 1.2 file at this path, relative to
    /// the workspace (AGE-1913; a guest sets `outputs/browser/session.har`).
    /// `None` (default): no trace is recorded.
    #[serde(default)]
    pub browser_trace_path: Option<String>,
    /// Sites the run may click and type on without asking, each with a mode
    /// (AGE-1915, ADR-0105/0108). Only from settings, never a tool argument.
    /// Empty by default: every action off Lane A origins asks.
    #[serde(default)]
    pub browser_act_on: Vec<ActOnSite>,
    /// Saved logins (ADR-0106). Only sessions for origins in
    /// `browser_act_on` are loaded. Secret; never logged.
    #[serde(default)]
    pub browser_sessions: Vec<SavedSession>,
    /// A host (hive) says nobody is attached to this run even though an
    /// approval channel exists (AGE-2038): a risky browser action returns
    /// `needs_approval` at once instead of waiting for a card nobody sees.
    /// False (default) leaves it to whether an approval channel exists.
    #[serde(default)]
    pub browser_unattended: bool,
    /// The browser itself takes pictures into `outputs/` (AGE-2008): the
    /// target control at "needs your OK" (`approval-<n>.png`), the page after
    /// each click that went through (`after-<n>.png`, newest 10), and the last
    /// page at close (`final.png`). Only on granted sites, never with a
    /// filled password field. False (default) writes nothing.
    #[serde(default)]
    pub browser_proof_screenshots: bool,
    /// One risky browser action a person approved on "Needs your OK"
    /// (AGE-2043). The browser lets the matching action through once for the
    /// session, then forgets it. Written by hive as
    /// `{"origin":…,"action":…,"url":…}` or null.
    #[serde(default)]
    pub browser_approved_action: Option<ApprovedBrowserAction>,
    /// When the browser's open-web policy is active (internet access on),
    /// also allow navigation to private/internal IPs (RFC-1918, etc.) on the
    /// user's own network. Off by default: an SSRF guard refuses these the
    /// same as any other private target. The link-local/cloud-metadata range
    /// (169.254.0.0/16) stays refused regardless of this setting (AGE-459).
    #[serde(default)]
    pub allow_private_network_access: bool,
    /// Expose the execute_code tool to the model.
    /// Python may run via Monty; other languages require Docker fallback.
    #[serde(default)]
    pub execute_code_enabled: bool,
    /// Enable Docker-based code execution sandbox.
    /// When disabled, execute_code runs in Monty-only mode and only supports
    /// stdlib Python snippets that Monty can handle.
    #[serde(default)]
    pub docker_code_execution_enabled: bool,
    /// Custom Docker host URI or socket path (e.g., "/run/user/1000/docker.sock"
    /// or "unix:///path/to/docker.sock"). When None, the app tries common default locations.
    #[serde(default)]
    pub docker_host: Option<String>,
    /// Maximum execution time in seconds
    pub timeout_seconds: u32,
    /// Maximum output size in bytes (prevents memory exhaustion)
    pub max_output_bytes: usize,
    /// Enable network isolation in sandbox (when available)
    pub network_isolation: bool,
    /// Refuse to run shell commands on the host when the sandbox is
    /// unavailable (bwrap blocked, not installed), instead of falling back to
    /// an unsandboxed shell. Off by default; hosted runs should turn it on.
    #[serde(default)]
    pub sandbox_required: bool,
    /// Maximum number of agentic turns (tool-call rounds) per response;
    /// `0` (the default) is no cap. An interactive user has Stop; headless
    /// runs get a wall-clock budget instead (`chatty-tui --max-duration`).
    #[serde(default = "default_max_agent_turns")]
    pub max_agent_turns: u32,
    /// Enable persistent agent memory (remember/search_memory tools).
    /// When enabled, the agent can store and recall information across conversations.
    #[serde(default = "default_true")]
    pub memory_enabled: bool,
    /// Look memory up on every user message and put the best hits in front
    /// of the model (off by default; needs `memory_enabled`).
    #[serde(default)]
    pub memory_auto_recall: bool,
    /// After each completed turn, have the model list the facts worth
    /// keeping from the conversation and store them in memory (off by
    /// default; needs `memory_enabled`; AGE-2547). Replaces the retired
    /// `memory_save_exchanges`, which old settings files may still hold and
    /// which is ignored.
    #[serde(default)]
    pub memory_auto_extract: bool,
    /// Enable semantic (vector) search for memory.
    /// Requires an embedding provider and model to be configured.
    #[serde(default)]
    pub embedding_enabled: bool,
    /// Say so before `invoke_agent` hands a prompt to an agent outside this
    /// user's fleet — a configured third-party URL, or a card learned from
    /// one (ADR-0011 C5).
    ///
    /// Off by default, and deliberately only a warning: whether an external
    /// agent should need an allowlist, a one-time confirmation, or nothing at
    /// all is a product decision that has not been made. This is the hook it
    /// will hang from.
    #[serde(default)]
    pub warn_on_external_agent: bool,
    /// Provider to use for computing embeddings.
    /// Independent of the chat model provider — allows e.g. Anthropic users
    /// to use OpenAI for embeddings while chatting with Claude.
    #[serde(default)]
    pub embedding_provider: Option<ProviderType>,
    /// Embedding model identifier (e.g., "text-embedding-3-small").
    #[serde(default)]
    pub embedding_model: Option<String>,
    /// How the agent's tools are offered to the model: all of them on
    /// every request, or a core plus groups loaded on demand. Absent from
    /// the file while it is the default, so existing settings (and their
    /// snapshots) do not change.
    #[serde(default, skip_serializing_if = "ToolLoading::is_all")]
    pub tool_loading: ToolLoading,
    /// Offer the `ask_user` tool (the input-required chain, ADR-0011 C7) to
    /// the model. On by default; an unattended run (e.g. a benchmark
    /// harness with no one to answer) sets this off via `chatty-tui
    /// --disable ask-user` so a stray call fails fast instead of blocking.
    /// Skipped when on, like `tool_loading`, so persisted settings files and
    /// snapshots stay byte-for-byte what they were until a run turns it off.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub ask_user_enabled: bool,
    /// Offer the todo-plan tools (`write_todos`, `verify_completion`) to the
    /// unprofiled main agent (AGE-2324). Off by default: with them offered
    /// on every request, some models wrote a list for every message and a
    /// run could burn thousands of calls updating it. A leader keeps them
    /// through its profile whatever this says. Skipped when off, like
    /// `terminal_access`, so persisted settings files stay what they were.
    #[serde(default, skip_serializing_if = "is_false")]
    pub plan_enabled: bool,
    /// Offer `terminal_read`, a read-only view of the user's own terminals
    /// (their tmux panes), to the model (AGE-577). Off by default: a
    /// terminal can show anything, secrets included. The tool is registered
    /// only when this is on and a terminal source has something to read.
    /// Skipped when off, like `tool_loading`, so persisted settings files and
    /// snapshots stay byte-for-byte what they were.
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminal_access: bool,
    /// Deliver a message the user sends while the agent works at the
    /// agent's next step, after the tool call running then (AGE-2329). On
    /// by default; off, every such message waits for the turn to end (the
    /// "after this turn only" choice). Only interactive turns that ask a
    /// model take messages in; headless and hosted runs always wait.
    /// Skipped when on, like `ask_user_enabled`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub mid_turn_messages: bool,
    /// With [`mid_turn_messages`](Self::mid_turn_messages): deliver every
    /// waiting message at the next step, instead of one per model call.
    /// Skipped when off.
    #[serde(default, skip_serializing_if = "is_false")]
    pub steer_all_at_once: bool,
    /// Where a relative output path goes, inside the workspace (AGE-1747):
    /// `compile_typst`'s `output_path`, `create_chart`'s `save_path`, and
    /// the `path` of `write_docx`, `write_excel` and `write_pptx` (and
    /// `edit_excel`'s `output_path`). Relative to the workspace root; hive
    /// sets `outputs/`, the directory it captures from a lease. `None`, the
    /// default, keeps every path where it always went. Skipped when unset,
    /// like `tool_loading`, so persisted settings files stay what they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_root: Option<std::path::PathBuf>,
}

/// The tool group names `--enable`/`--disable`/`--only` and an agent spec's
/// `tools.disable` recognise, in one place.
pub const TOOL_GROUPS: &[&str] = &[
    "shell",
    "fs-read",
    "fs-write",
    "fetch",
    "git",
    "code-exec",
    "docker-exec",
    "ask-user",
    "terminal",
    "plan",
];

/// [`TOOL_GROUPS`] as one line, for error messages.
pub const VALID_TOOL_GROUPS: &str =
    "shell, fs-read, fs-write, fetch, git, code-exec, docker-exec, ask-user, terminal, plan";

/// The group a tool-group name names. Callers spell groups several ways —
/// the Harbor benchmark adapter passes `--disable ask_user` (the tool's own
/// name), and a spec's `disable` may say `fs_write` — and an unknown name is
/// a hard error, so accept any case, `_` for `-`, and the name of the one
/// tool a group stands for.
pub fn canonical_tool_group(name: &str) -> String {
    let group = name.trim().to_ascii_lowercase().replace('_', "-");
    match group.as_str() {
        "shell-execute" => "shell".to_string(),
        "execute-code" => "code-exec".to_string(),
        "terminal-read" => "terminal".to_string(),
        _ => group,
    }
}

/// Flip one named tool group on `settings`, so the group vocabulary (and
/// its docker-exec/code-exec coupling) is defined in exactly one place.
pub fn set_tool_group(
    settings: &mut ExecutionSettingsModel,
    name: &str,
    on: bool,
) -> anyhow::Result<()> {
    let canonical = canonical_tool_group(name);
    match canonical.as_str() {
        // A stray empty entry (`--enable shell,`) names nothing.
        "" => {}
        "shell" => settings.enabled = on,
        "fs-read" => settings.filesystem_read_enabled = on,
        "fs-write" => settings.filesystem_write_enabled = on,
        "fetch" => settings.fetch_enabled = on,
        "git" => settings.git_enabled = on,
        "code-exec" => settings.execute_code_enabled = on,
        "docker-exec" => {
            if on {
                // Docker execution implies code-exec is on too.
                settings.execute_code_enabled = true;
            }
            settings.docker_code_execution_enabled = on;
        }
        "ask-user" => settings.ask_user_enabled = on,
        "terminal" => settings.terminal_access = on,
        "plan" => settings.plan_enabled = on,
        _ => anyhow::bail!("Unknown tool group '{name}' (valid: {VALID_TOOL_GROUPS})"),
    }
    Ok(())
}

/// Whether the named tool group is on in `settings`, or `None` for a name
/// that is not a group (an empty one included).
pub fn tool_group_enabled(settings: &ExecutionSettingsModel, name: &str) -> Option<bool> {
    Some(match canonical_tool_group(name).as_str() {
        "shell" => settings.enabled,
        "fs-read" => settings.filesystem_read_enabled,
        "fs-write" => settings.filesystem_write_enabled,
        "fetch" => settings.fetch_enabled,
        "git" => settings.git_enabled,
        "code-exec" => settings.execute_code_enabled,
        "docker-exec" => settings.docker_code_execution_enabled,
        "ask-user" => settings.ask_user_enabled,
        "terminal" => settings.terminal_access,
        "plan" => settings.plan_enabled,
        _ => return None,
    })
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_true() -> bool {
    true
}

/// No cap: a cap of 10 ended real tasks mid-way — the same local model
/// through Codex CLI (which has none) needed more than 50 commands for 5 of
/// its 8 SWE-bench wins.
fn default_max_agent_turns() -> u32 {
    0
}

impl Default for ExecutionSettingsModel {
    fn default() -> Self {
        Self {
            enabled: false, // Opt-in by default for security
            approval_mode: ApprovalMode::AutoApproveSandboxed,
            workspace_dir: None,
            filesystem_read_enabled: true, // Enabled by default when workspace is set
            filesystem_write_enabled: true, // Enabled by default when workspace is set
            fetch_enabled: true,           // Enabled by default for zero-config web access
            git_enabled: false,            // Opt-in: requires workspace with git repo
            browser_enabled: false,        // Opt-in: may download a Chrome build on first use
            browser_no_sandbox: false,
            browser_upstream_proxy: None,
            browser_upstream_token: None,
            browser_trace_path: None,
            browser_act_on: Vec::new(),
            browser_sessions: Vec::new(),
            browser_unattended: false,
            browser_proof_screenshots: false,
            browser_approved_action: None,
            allow_private_network_access: false, // Opt-in: SSRF guard blocks private IPs by default
            execute_code_enabled: false,         // Opt-in: exposes execute_code to the model
            docker_code_execution_enabled: false, // Opt-in: requires Docker
            docker_host: None,
            timeout_seconds: 30,
            max_output_bytes: 51200, // 50KB
            network_isolation: false,
            sandbox_required: false,
            max_agent_turns: default_max_agent_turns(),
            memory_enabled: true, // Enabled by default for cross-conversation recall
            memory_auto_recall: false,
            memory_auto_extract: false,
            warn_on_external_agent: false,
            embedding_enabled: false, // Opt-in: requires embedding provider
            embedding_provider: None,
            embedding_model: None,
            tool_loading: ToolLoading::All,
            ask_user_enabled: true,
            plan_enabled: false, // Opt-in: a todo list on every message wastes calls
            terminal_access: false, // Opt-in: the terminal may show secrets
            mid_turn_messages: true,
            steer_all_at_once: false,
            output_root: None, // Outputs go where the tool call says
        }
    }
}

/// A risky browser action that was approved (AGE-2043): the same fields as
/// the `needs_approval` error the browser returned for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedBrowserAction {
    /// Origin of the page, e.g. `https://shop.example`.
    pub origin: String,
    /// Page address without query or fragment.
    pub url: String,
    /// `<role "name"> on <page title>`, as `needs_approval` reported it.
    pub action: String,
}

#[cfg(test)]
mod approved_action_tests {
    use super::{ApprovedBrowserAction, ExecutionSettingsModel};

    #[test]
    fn deserializes_what_hive_writes_or_null() {
        let mut v = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        v["browser_approved_action"] = serde_json::json!({
            "origin": "https://shop.example",
            "action": "button \"Refund $84.50\" on Order 1037",
            "url": "https://shop.example/orders/1037",
        });
        let m: ExecutionSettingsModel = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(
            m.browser_approved_action,
            Some(ApprovedBrowserAction {
                origin: "https://shop.example".into(),
                url: "https://shop.example/orders/1037".into(),
                action: "button \"Refund $84.50\" on Order 1037".into(),
            })
        );
        v["browser_approved_action"] = serde_json::Value::Null;
        let m: ExecutionSettingsModel = serde_json::from_value(v.clone()).unwrap();
        assert!(m.browser_approved_action.is_none());
        v.as_object_mut().unwrap().remove("browser_approved_action");
        let m: ExecutionSettingsModel = serde_json::from_value(v).unwrap();
        assert!(m.browser_approved_action.is_none());
    }
}

#[cfg(test)]
mod browser_unattended_tests {
    use super::ExecutionSettingsModel;

    #[test]
    fn browser_unattended_defaults_off_and_old_files_load() {
        assert!(!ExecutionSettingsModel::default().browser_unattended);
        let mut v = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        v.as_object_mut().unwrap().remove("browser_unattended");
        let loaded: ExecutionSettingsModel = serde_json::from_value(v).unwrap();
        assert!(!loaded.browser_unattended);
    }

    #[test]
    fn browser_proof_screenshots_defaults_off_and_old_files_load() {
        assert!(!ExecutionSettingsModel::default().browser_proof_screenshots);
        let mut v = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        v.as_object_mut()
            .unwrap()
            .remove("browser_proof_screenshots");
        let loaded: ExecutionSettingsModel = serde_json::from_value(v).unwrap();
        assert!(!loaded.browser_proof_screenshots);
    }
}

#[cfg(test)]
mod ask_user_serde_tests {
    use super::{ApprovalMode, ExecutionSettingsModel};

    /// The other keys of the file are snake_case, so `approval_mode` accepts
    /// snake_case too; an unknown value still fails (AGE-919).
    #[test]
    fn approval_mode_accepts_snake_case_aliases() {
        for (text, want) in [
            ("always_ask", ApprovalMode::AlwaysAsk),
            ("auto_approve_sandboxed", ApprovalMode::AutoApproveSandboxed),
            ("auto_approve_all", ApprovalMode::AutoApproveAll),
            ("AutoApproveSandboxed", ApprovalMode::AutoApproveSandboxed),
        ] {
            let got: ApprovalMode = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(got, want, "{text}");
        }
        assert!(serde_json::from_str::<ApprovalMode>("\"x\"").is_err());
    }

    /// AGE-2324: the todo-plan tools are a tool group, off by default and
    /// absent from a settings file while off.
    #[test]
    fn the_plan_group_is_off_by_default_and_toggles() {
        let mut settings = ExecutionSettingsModel::default();
        assert_eq!(super::tool_group_enabled(&settings, "plan"), Some(false));
        assert!(
            serde_json::to_value(&settings)
                .unwrap()
                .get("plan_enabled")
                .is_none()
        );
        super::set_tool_group(&mut settings, "plan", true).unwrap();
        assert!(settings.plan_enabled);
        assert_eq!(
            serde_json::to_value(&settings).unwrap()["plan_enabled"],
            true
        );
        let back: ExecutionSettingsModel =
            serde_json::from_value(serde_json::to_value(&settings).unwrap()).unwrap();
        assert!(back.plan_enabled);
    }

    /// A settings file or snapshot written before `ask_user_enabled` existed
    /// must serialize to the same bytes, and a missing key reads as on.
    #[test]
    fn ask_user_enabled_is_absent_when_on_and_defaults_on() {
        let json = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        assert!(json.get("ask_user_enabled").is_none());

        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(back.ask_user_enabled);

        let off = ExecutionSettingsModel {
            ask_user_enabled: false,
            ..Default::default()
        };
        let json = serde_json::to_value(&off).unwrap();
        assert_eq!(json["ask_user_enabled"], false);
        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(!back.ask_user_enabled);
    }

    /// `terminal_access` is off by default and, like `ask_user_enabled`,
    /// absent from the serialized settings until it is turned on.
    #[test]
    fn terminal_access_is_off_by_default_and_absent_when_off() {
        let json = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        assert!(json.get("terminal_access").is_none());
        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(!back.terminal_access);

        let on = ExecutionSettingsModel {
            terminal_access: true,
            ..Default::default()
        };
        let json = serde_json::to_value(&on).unwrap();
        assert_eq!(json["terminal_access"], true);
        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(back.terminal_access);
    }

    /// AGE-1747: no output root by default, absent from the serialized
    /// settings until one is set, and kept across a round trip.
    #[test]
    fn output_root_is_unset_by_default_and_absent_when_unset() {
        let json = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        assert!(json.get("output_root").is_none());
        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert_eq!(back.output_root, None);

        let set = ExecutionSettingsModel {
            output_root: Some("outputs".into()),
            ..Default::default()
        };
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["output_root"], "outputs");
        let back: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert_eq!(back.output_root, Some("outputs".into()));
    }
}

#[cfg(test)]
mod memory_recall_tests {
    use super::*;

    #[test]
    fn the_recall_and_extract_settings_default_off_and_load_from_an_old_file() {
        let defaults = ExecutionSettingsModel::default();
        assert!(!defaults.memory_auto_recall && !defaults.memory_auto_extract);
        let mut json = serde_json::to_value(&defaults).unwrap();
        let fields = json.as_object_mut().unwrap();
        fields.remove("memory_auto_recall");
        fields.remove("memory_auto_extract");
        let old: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(!old.memory_auto_recall && !old.memory_auto_extract);
    }

    #[test]
    fn a_file_with_the_retired_save_exchanges_setting_still_loads() {
        let mut json = serde_json::to_value(ExecutionSettingsModel::default()).unwrap();
        json["memory_save_exchanges"] = serde_json::Value::Bool(true);
        let old: ExecutionSettingsModel = serde_json::from_value(json).unwrap();
        assert!(!old.memory_auto_extract);
    }
}
