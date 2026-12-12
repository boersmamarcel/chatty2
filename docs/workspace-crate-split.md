# Workspace crate split

**When to read this:** You are about to add code and need to decide which crate it
belongs in, or you need to know how chatty-core types become GPUI globals.

Chatty is a Cargo workspace. The three application crates:

| Crate | Purpose | GPUI dependency? |
|:------|:--------|:-----------------|
| **chatty-core** | Models, services, tools, settings, repositories, factories | No |
| **chatty-gpui** | Desktop UI: views, controllers, stream manager, notifiers | Yes |
| **chatty-tui** | Terminal UI: single-session chat, headless/pipe mode | No |

chatty-core never depends on either frontend. The dependency direction is:

```
chatty-gpui ──depends on──► chatty-core (with the gpui-globals feature)
chatty-tui  ──depends on──► chatty-core (without it)
```

The other workspace crates (WASM runtime, module registry, protocol gateway, module
SDK, Hive clients, research crates) are listed in [system-overview.md](system-overview.md).
Two of them sit *below* chatty-core:

| Crate | Purpose |
|:------|:--------|
| **chatty-fabric** | The broker's pure state (ADR-0020): who is on the fabric, which runs are in flight, the edge log, and the `Transport` trait `invoke_agent`/`list_agents` call through |
| **chatty-guard** | The network and file guards (AGE-2571): `ssrf_guard`, `path_validator`, `no_follow_write`, `filesystem_service`, `http_client`. `#![forbid(unsafe_code)]` |
| **chatty-tools-docs** | The document and data tools (AGE-2602, phase 3b). So far the archive tools (`archive_tool`: `list_archive`, `extract_archive`) behind the `archive` feature, which `chatty-core`'s `archive` feature forwards. Phase 3b is closed (see below) |
| **chatty-browser** | The built-in browser (AGE-2577): the CDP session (`browser`), `browser_tools`, `browser_use_tool` and `SavedSession`. The heavy dependencies sit behind its `browser` feature, which `chatty-core`'s `browser` feature forwards |

Both chatty-core and chatty-protocol-gateway depend on chatty-fabric, so it depends
on neither, and never on axum, wasmtime, hive-client, gpui or reqwest
(`crates/chatty-fabric/tests/no_heavy_deps.rs` fails the build if it does). chatty-core
payloads (`InvokeAgentProgress`, conversations, usage) cross it as `serde_json::Value`;
chatty-core converts them at its edge (`services::fabric_transport`, from BI-4).

chatty-guard never depends on chatty-core, a parser, database, browser, UI or keychain
crate (`crates/chatty-guard/tests/no_heavy_deps.rs` fails the build if it does).
chatty-core re-exports each module at its old path (`chatty_core::services::ssrf_guard`
and so on), so no other crate changed. `scripts/check-http-client.sh` (run by
`scripts/ci-checks.sh`) fails when a tool builds a bare `reqwest::Client` outside the
allow-list `scripts/check-http-client-allow.txt`.

chatty-tools-docs depends on chatty-tool-api and chatty-guard, never on chatty-core or
chatty-secrets, so a parser cannot name the secret store, the session, the approval stores
or the spend gate (`crates/chatty-tools-docs/tests/no_heavy_deps.rs` fails the build if it
does). chatty-core re-exports `archive_tool` at `chatty_core::tools::archive_tool`. The one
test that needs the pdf and docx tools, `a_zip_with_a_pdf_and_a_docx_is_listed_extracted_and_read`,
stays in chatty-core (`tools/archive_read_tests.rs`).

Phase 3b is closed. The chart tool (`create_chart`), `chart_svg_renderer`,
`mermaid_renderer_service` and `math_renderer_service` stay in `chatty-core`, by decision
[AGE-2646](https://linear.app/agents-research/issue/AGE-2646/decide-where-the-chart-tool-and-its-renderers-live-follow-up-to-age)
(2026-12-07): the phase isolates parsers of untrusted files, while the chart tool renders specs the
model writes, and moving them would need a `gpui`-free renderer crate or a seam in `chatty-tool-api`.
Do not file the move again.

chatty-browser depends on chatty-tool-api and chatty-guard, never on chatty-core or
chatty-secrets (`crates/chatty-browser/tests/no_heavy_deps.rs` fails the build if it does).
chatty-core re-exports `browser` at `chatty_core::services::browser`, `browser_tools` and
`browser_use_tool` under `chatty_core::tools`, and `SavedSession` from
`settings::models::execution_settings`; the serde format is unchanged. The 21 live tests
moved with it (`crates/chatty-browser/tests/browser_live.rs`).

## The `gpui-globals` feature

chatty-core types (stores, settings models, services) must implement GPUI's `Global`
trait for chatty-gpui to use `cx.set_global()` / `cx.global()`, but chatty-core must
not link GPUI for the terminal build. The `impl Global` blocks therefore live in one
conditional module:

```toml
# crates/chatty-core/Cargo.toml
[features]
gpui-globals = ["dep:gpui"]

[dependencies]
gpui = { workspace = true, optional = true }
```

```rust
// crates/chatty-core/src/lib.rs
#[cfg(feature = "gpui-globals")]
mod gpui_globals;

// crates/chatty-core/src/gpui_globals.rs
impl Global for crate::settings::models::GeneralSettingsModel {}
impl Global for crate::session::ConversationsStore {}
// … every type that needs cx.set_global()
```

chatty-gpui enables the feature in its `chatty-core` dependency; chatty-tui does not,
and instead holds core services and models as fields on its `ChatEngine`.

To add a new global type: define it in chatty-core, add
`impl Global for crate::…::MyStore {}` to `gpui_globals.rs`, then call
`cx.set_global(MyStore::new())` from chatty-gpui as usual.

## Decision criteria

Ask: **"Does this code need GPUI's `Context`, `Window`, `Entity`, `Render`, or
`EventEmitter`?"**

- **Yes** → chatty-gpui
- **No, but it is terminal rendering or TUI-only orchestration** → chatty-tui
- **No** → chatty-core

Anything that both frontends could run — stream processing, tool execution, settings
persistence, token counting — belongs in chatty-core even if only one frontend uses
it today. The `ui-sync-check` workflow flags a change in one UI crate without the other.

## Rules for the edge crates

Every crate split off `chatty-core`'s edges (`chatty-guard`, `chatty-secrets`,
`chatty-tool-api`, `chatty-browser`, `chatty-tools-docs`) follows the same three
rules (AGE-2894). Its `lib.rs` carries `#![forbid(unsafe_code)]`. Its
`tests/no_heavy_deps.rs` walks the resolved dependency graph and fails when a
forbidden crate appears (`chatty-guard`'s may reach exactly one workspace crate,
`hive-client`, for the shared loopback predicates). And it builds no HTTP client
of its own: `scripts/check-http-client.sh` searches `chatty-core`,
`chatty-browser` and `chatty-tools-docs` for `reqwest::Client::new`/`builder`
and fails unless the file is in `scripts/check-http-client-allow.txt` with a
reason that says where the URL comes from; a URL the model can choose goes
through `chatty_guard`'s address check, never the allow-list.

## No re-exports of core modules

chatty-gpui and chatty-tui import chatty-core's UI-agnostic modules (`auth`,
`exporters`, `factories`, `repositories`, `tools`) as `chatty_core::…` at every call
site rather than re-exporting them under a local path, so a definition's crate is
visible from its import;
[`scripts/check-no-core-reexports.sh`](https://github.com/boersmamarcel/chatty2/blob/main/scripts/check-no-core-reexports.sh),
run in CI, fails the build if either crate re-introduces such a re-export.

> [!NOTE]
> If you grep for a definition under `crates/chatty-gpui/src/` and find nothing, it
> lives under `crates/chatty-core/src/`.
