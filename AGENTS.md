# AGENTS.md

<!-- DO NOT REMOVE: ownership contract pointer. Regenerating this file must preserve it. -->
> Research crates carry reserved symbols; read [`RESERVED.md`](RESERVED.md) before touching
> them. It also holds the issue-label and auto-ship rules. Ordinary chatty2 work is unaffected.

Quick-start guide for AI coding agents working in this repository.
Optimized for limited context windows: read this first, then dive deeper
via the links below.

For human-oriented documentation, see the [user guides](docs-site/src/user/getting-started.md)
(published at <https://boersmamarcel.github.io/chatty2/>). The repo
[`README.md`](README.md) is a short landing page (download, links, dev
quick-start). For coding patterns see [`CLAUDE.md`](CLAUDE.md). For
architecture, see [`docs/INDEX.md`](docs/INDEX.md).

---

## What is this repo?

**Chatty** — a desktop and terminal AI agent built in Rust. Two binaries
(GPUI desktop app, Ratatui terminal app) backed by a shared, UI-agnostic
core crate.

## Workspace map

```
crates/
├── chatty-core/              # UI-agnostic: models, services, tools, settings,
│                             #   repositories, factories, exporters
├── chatty-gpui/              # Desktop binary `chatty` (GPUI)
├── chatty-tui/               # Terminal binary `chatty-tui` (Ratatui)
│                             #   also: --headless, --pipe, and acp (stdio) modes
├── chatty-terminal/          # Embedded terminal model: PTY + alacritty Term (no UI)
├── chatty-wasm-runtime/      # Wasmtime runtime for WASM agent modules
├── chatty-module-registry/   # Module discovery, manifest, lifecycle
├── chatty-protocol-gateway/  # HTTP gateway: OpenAI / MCP / A2A protocols
├── chatty-tool-api/          # What a tool needs from its host: tool error mapping, path helpers,
│                             #   write/execution approval stores, execution-settings types (AGE-2574)
├── chatty-browser/           # Built-in browser: CDP session, browser tools, SavedSession (AGE-2577)
├── chatty-tools-docs/        # Document and data tools above chatty-tool-api (archive tools; phase 3b closed, chart tool and renderers stay in chatty-core, AGE-2646)
├── chatty-fabric/            # Broker's pure state: Directory, TaskTable, EdgeLog, Transport trait,
│                             #   EndpointBudget/RunPermit, swarm.rs (nested-run event forwarding)
├── chatty-module-sdk/        # SDK for `wasm32-wasip2` modules (standalone)
├── chatty-trace/             # Research: traces / ATIF / FeedbackFn (AGE-5, ships)
├── chatty-playbook/          # Research: ACE playbook (AGE-17, ships)
├── chatty-flow/              # Research: AFlow WorkflowRepr + IR (AGE-13, ships)
├── chatty-optimize/          # Research: GEPA/AFlow + paired stats + QA loaders
├── hive-client/              # Hive registry client
├── hive-e2e/                 # Nightly chatty × Hive contract/trust suite (ignored, run by plugin-e2e.yml)
└── hive-billing-sdk/         # Billing SDK (separate Cargo.lock)

modules/                      # Reference WASM agent modules (echo, benford)
docs/                         # Deep-dive architecture and design docs
scripts/                      # Packaging + setup scripts
```

**Dependency direction:** `chatty-gpui` and `chatty-tui` depend on
`chatty-core`. `chatty-core` never depends on a UI crate. GPUI's `Global`
trait impls live behind the `gpui-globals` feature.

## Where things live (cheat sheet)

| You want to… | Look here |
|---|---|
| Add an LLM provider | `crates/chatty-core/src/factories/agent_factory/` + `ProviderType` |
| Add an LLM tool | `crates/chatty-core/src/tools/`, register in `agent_factory.rs` |
| Add a service | UI-agnostic → `crates/chatty-core/src/services/`. UI-specific → `crates/chatty-gpui/src/chatty/services/` |
| Add a setting | model in `chatty-core/src/settings/models/`, repo in `chatty-core/src/settings/repositories/`, UI in `chatty-gpui/src/settings/views/` |
| Add a desktop view | `crates/chatty-gpui/src/chatty/views/` — emit events to `ChattyApp` |
| Add a terminal view | `crates/chatty-tui/src/ui/` |
| Add a workspace-global singleton | Define in `chatty-core`, add `impl Global` in `chatty-core/src/gpui_globals.rs` |
| Find all process-wide statics | Singleton inventory at top of `crates/chatty-core/src/lib.rs` |
| Persist data | JSON repo in `chatty-core/src/settings/repositories/`, or SQLite in `chatty-core/src/repositories/` |
| Add a slash command | Spec, `/compact`, A2A launch and slash-menu state: `crates/chatty-core/src/slash_commands.rs` (shared); desktop handler: `crates/chatty-gpui/src/chatty/controllers/app_controller/slash_commands.rs`; TUI: `crates/chatty-tui/src/engine/commands.rs` |

## Build / test / lint — single source of truth

**The CI workflow** ([`.github/workflows/ci.yml`](.github/workflows/ci.yml))
**is the ground truth.** If a command is not here, it is not what CI runs.

Docs-only PRs (and other diffs that do not match the Rust path filter in
`ci.yml`) skip compile, test, and clippy. The required `test` check still
goes green. Stale CI runs on the same PR are cancelled on the next push.

```bash
make setup            # one-time: install Linux deps + wasm32-wasip2 target
make build            # cargo build (debug)
make test             # cargo test --all-features -- --test-threads=1  (matches CI)
make test-fast        # cargo test -p chatty-core --lib  (quick inner loop)
make test-tui         # cargo test -p chatty-tui          (TUI changes only)
make test-gpui        # cargo test -p chatty-gpui         (GPUI changes only)
make test-gateway     # cargo test -p chatty-protocol-gateway  (gateway changes only)
make lint             # cargo clippy --all-features --all-targets -- -D warnings  (matches CI)
make fmt              # cargo fmt
make fmt-check        # cargo fmt --check
make wasm-modules     # build every WASM module and test fixture (needed by tests)
make wasm-template    # cargo-generate a module from templates/module and build it (needs cargo-generate)
make test-benford     # the benford plugin's own unit tests, on the host target
make lint-module-sdk  # clippy chatty-module-sdk for wasm32-wasip2
make test-billing-sdk # hive-billing-sdk's tests, on the host target
make docs-gen         # regenerate docs/generated reference pages
make docs             # sync + build mdBook site (docs-site/book/)
make docs-serve       # local preview at http://localhost:3000
make docs-check-links # lychee link check, sources + built site (AGE-117)
make docs-check-nav   # INDEX.md + SUMMARY.md drift check (AGE-116)
make docs-check-frontmatter  # optional YAML frontmatter schema (AGE-115)
make docs-check-leakage      # user guides must not carry contributor material
make docs-check-reference    # reference tables match tool_registry.rs and friends
make docs-check       # all of the docs checks above
make animations       # re-record README/docs GIFs (scripts/animations/README.md)
make desktop-smoke    # start the desktop app, run scripted turns, check what it did (scripts/desktop-smoke/README.md)
target/debug/chatty --self-check   # no window: every tool is in the binary, its libraries load, and the tool hash it prints
make ci               # everything the Rust CI path runs, locally, in order
```

Or use cargo directly:

```bash
cargo build
cargo test --all-features
cargo fmt --check
cargo clippy --all-features --all-targets -- -D warnings
```

### Test-thread footgun (pdfium fixed, AGE-176; CI/`make test` still serialize, AGE-600)

`chatty-core` tests used to intermittently die with SIGTRAP because pdfium,
which is not thread-safe, was driven from several test threads at once
(concurrent `FPDF_InitLibrary` hits a Chromium `CHECK` = `int3` = SIGTRAP;
concurrent rendering corrupts its heap). `create_pdfium()` now returns a
`PdfiumHandle` that holds a process-wide lock for as long as the caller uses
pdfium (`crates/chatty-core/src/services/pdfium_utils.rs`), so never take a
second handle while holding one on the same thread — that SIGTRAP is fixed.
Despite that fix, `ci.yml`'s "Run tests" step still passes `--test-threads=1`
(GitHub-hosted runners have shown other, unrelated intermittent SIGTRAPs
under parallel `cargo test`), and `make test` was brought back in line with
it for the same reason (AGE-600) — don't remove `--test-threads=1` from
either as if it were a leftover pdfium workaround. If a SIGTRAP, SIGSEGV or
SIGABRT comes back, look for a new pdfium call that bypasses
`create_pdfium()` first.

### Windows footgun

`ci.yml` never compiles for Windows on a PR — `windows-latest` only runs in
`warm-release-cache`, which is gated `if: push && ref == main` (a cache
warmer, not a required check). A Windows-only compile error (e.g. code that
should be `#[cfg(unix)]`, like the broker/participant modules, AGE-339) rides
straight to `main` and isn't caught until `build-windows` fails during a
release, shipping an assetless tag. If you touch platform-conditional code,
don't trust a green PR as proof Windows still builds.

### Disk footgun

A full `cargo test --all-features` needs about 16 GiB of `target/` even with
the workspace's trimmed dependency debuginfo (`[profile.dev.package.*]` in
the root `Cargo.toml`); at Cargo's defaults it needs 28+ GiB and can run a
small disk out of space mid-link. See
[`docs/build-disk-usage.md`](docs/build-disk-usage.md) before building on a
constrained sandbox or CI runner.

### WASM module prebuild

Tests that load real plugins (`echo_plugin_e2e`, the sandbox, registry and
conformance suites, `plugins_headless`) read them from `target/wasm-fixtures/`,
which is build output. Build them (once per checkout) before running the full
test suite; without them those tests fail at once with the path they looked
at and this command:

```bash
make wasm-modules   # scripts/build-wasm-fixtures.sh; needs the wasm32-wasip2 target
```

## Running

```bash
cargo run -p chatty-gpui              # desktop app
cargo run -p chatty-tui               # terminal app
cargo run -p chatty-tui -- --help     # CLI options (headless / pipe / direct providers)
```

## Conventions to follow

These are the patterns the codebase already uses. Follow them; don't
invent new ones. See [`CLAUDE.md`](CLAUDE.md) for full rationale and
examples.

- **Event-driven entity communication** — Use `EventEmitter` +
  `cx.subscribe()`. No `Arc<dyn Fn>` callbacks between entities.
  See [`docs/entity-communication.md`](docs/entity-communication.md).
- **Optimistic updates** — Update the in-memory global immediately, then
  persist asynchronously with logged errors.
- **Entity refs in globals** — Default to `GlobalWeakEntity<T>` (avoids
  circular ownership); use `GlobalStrongEntity<T>` only when the global
  must keep the entity alive itself (e.g. `StreamManager`,
  `ModelsNotifier`).
- **Stream lifecycle** — All LLM streams go through `StreamManager` with
  cancellation tokens; the stream loop never updates UI directly, it
  emits events. Streams carry a monotonic epoch so a stale `StreamEnded`
  can't tear down a newer turn, and a shared stall watchdog
  (`chatty-core/src/services/stream_processor.rs`) ends a turn after 180s
  of silence; `--headless` auto-resumes a stalled turn itself, up to
  `HEADLESS_STALL_RESUME_ATTEMPTS` (2) times, before failing the run. A
  delegated worker's unrendered model output (reasoning, tool-call
  deltas), and each watchdog tick while a tool call runs in silence
  (`on_tool_wait`, AGE-3598), reaches its caller as a rate-limited
  `InvokeAgentProgress::Heartbeat` (at most one per `HEARTBEAT_INTERVAL`
  = 30s) that counts as activity and nothing else (AGE-932).
  See [`docs/stream-manager.md`](docs/stream-manager.md).
- **Turn budget** — `TurnBudget` (`chatty-core/src/services/turn_budget.rs`)
  is a rig hook every `stream_prompt` call registers: it tells the model
  how many tool turns are left once most of the budget is spent, and gives
  it one final tool-free call to answer instead of letting rig's
  `MaxTurnsError` swallow an in-progress reply. `max_agent_turns` defaults
  to `0` (no cap, not the old 10); an unattended run with no cap
  (`--headless`, `--pipe`, a delegated worker) instead runs under a
  wall-clock budget, `chatty-tui --max-duration <secs|30m|2h>` (default
  30m).
- **Error handling** — Don't `.ok()` away errors silently. Log as
  `warn!()` for non-critical paths; propagate with `?` for critical I/O.
- **Tool errors** — Every `impl Tool`'s error path must go through
  `map_tool_error(tool_name, error)` (`chatty-core/src/tools/mod.rs`), not
  rig's default `Tool::map_error`, or the model/transcript only ever see
  the redacted string `"the tool failed"`. See "Tool Error Reporting
  Pattern" in CLAUDE.md.
- **MCP API keys** — When sending MCP config to the LLM, report
  `has_api_key()`, never the `api_key` field; a `"****"`
  (`MASKED_API_KEY_SENTINEL`) sent back by the model means "keep the stored
  value". See "Security Practices" in CLAUDE.md.
- **Rust edition** — 2024. Use `LazyLock`/`OnceLock` (std) rather than
  `lazy_static`/`once_cell`.
- **GPUI / gpui-component skills** — When changing desktop UI, load
  `.claude/skills/gpui` and `.claude/skills/gpui-component` (vendored from
  `npx skills add longbridge/gpui-component`; lockfile `skills-lock.json`).
- **Desktop screenshot harness** — A desktop UI change is not done until it
  has been seen running. `.claude/skills/desktop-screenshot` starts the app
  under Xvfb on an isolated config, drives it with XTest (`x.py`), and
  screenshots it; read the PNGs and attach them to the Linear issue. It also
  lists the gpui traps that only a live run shows.
- **Transcript blocks** — Typed block/turn types in
  `chatty-gpui/src/chatty/views/transcript/` render the transcript;
  persistence stays untyped (`MessageEntry` + `system_trace` JSON) in
  chatty-core. Don't leak transcript block types into chatty-core.
  chatty-tui has its own parallel `MessageBlock` enum
  (`chatty-tui/src/engine/mod.rs`) matching the desktop's behaviour
  (activity folds, inline approvals, plan, error, diff) without sharing
  widgets or a chatty-gpui dependency — see CLAUDE.md. The gpui transcript
  list uses gpui's `list`/`ListState` (measured heights), not
  `v_virtual_list` (predicted heights) — see CLAUDE.md.
- **Tool failure signal is text, not a flag** — `map_tool_error()`'s
  `Error: {tool_name}: {message}` prefix is the only thing that tells
  `llm_service::tool_result_looks_like_error` a tool call failed. Don't
  drop or reword that prefix. See CLAUDE.md.
- **Stale docs** — If a change alters a fact a page claims, update that
  page in the same PR. `update-agent-docs.yml` only safety-nets
  `AGENTS.md` / `CLAUDE.md`. See the Documentation section of
  [`CONTRIBUTING.md`](CONTRIBUTING.md#documentation).
- **Experiments live in harbor-chatty, not here** — pre-registrations, run
  reports, spikes, benchmark harnesses and their task fixtures go in the
  private `harbor-chatty` repo under `experiments/`. chatty2 keeps the
  research crates' design notes (`docs/research/modules/`), process docs,
  baselines its own benches check against, and a short summary in the user
  guide for any result a shipped feature relies on. Never commit one-off
  helper scripts or agent work notes (implementation summaries, plans).

## Moving code between crates (a `move` pull request)

`chatty-core` is being split at its edges. A pull request that moves code from
one crate to another carries the label `move` and changes **nothing else**:

- Files move with `git mv`, tests with them. Edits are limited to `use` paths,
  `mod` lines, the visibility a new crate boundary needs, and `Cargo.toml`.
- No renamed function, no changed logic, no reformatting of moved code, no
  dependency bump, no test rewritten, deleted or ignored. A fix found on the
  way goes in its own pull request, first.
- `chatty-core` re-exports each moved module at its old path, so no other crate
  changes in the same pull request.

**Before a move issue is filed**, measure whether it is a pure move:
`scripts/check-move-deps.sh <source-crate> <target-crate> <files to move>...`. It
lists what the files import that the target would lack (`crate::` modules that
stay behind, the source crate's own paths, third-party dependencies the target
does not have) and ends with `measured: pure move` or `measured: needs <list>`.
Paste that last line into the issue. A move that needs something is not filed
until that something is decided; and a part an earlier NOT DONE already named as
blocked is not filed again until its blocker is decided. It reads source text, so
`cargo check -p <target>` in the move itself remains the proof.

Five checks prove it. CI runs them when the pull request carries the label
`move` **or its branch name contains `-move-`** (the queue names the branch of
an issue titled "Move …" that way), in the jobs `move-checks` and
`feature-matrix` and in the last step of `test`:

| Check | Command | Fails when |
| -- | -- | -- |
| Same tests | `scripts/check-test-count.sh origin/main HEAD` | a test function name is gone, or there are more `#[ignore]`s |
| Same tools for the model | `scripts/prompt-surface.sh --check --all` | the tool names, descriptions, schemas or order differ from `prompt-surface.lock` |
| Same dependencies | `scripts/check-lock-diff.sh origin/main HEAD` | `Cargo.lock` differs in anything but workspace members |
| Every feature set compiles | `feature-matrix` in CI | `chatty-core` stops compiling in a set hive builds |
| The product still works end to end | commit status `suite-smoke`, which `test` waits for | the joint suite's smoke tier (harbor-chatty, 19 tasks, scripted model) does not meet its gate on this commit |

The `suite-smoke` status is posted by a watcher on the maintainer's machine:
the suite is private and its tasks need Docker, so it cannot run in this
repository's CI. Nothing to do on your side but wait for it.

**A new repository check goes in `scripts/ci-checks.sh`,** which the `test`
job runs, never into a workflow file: `.github/**` is a gate path, and a pull
request that edits one is held for a person.

A process spawn in chatty-core, chatty-browser or chatty-secrets goes through
`chatty_guard::process::command` / `async_command`, not `Command::new`;
`scripts/check-spawn.sh` fails otherwise (test code and files listed in
`scripts/spawn-allowlist.txt` with a reason are exempt).

`cargo test` checks the lock for the default feature set on every pull request
(`prompt_surface_matches_lock`). When you add, remove, rename or reword a tool
**on purpose**, run `scripts/prompt-surface.sh --update --all` and commit
`prompt-surface.lock` with the change; that is not a `move` pull request.

**A branch open across a "Bump version" merge** (a release runs about every two
hours, a move pull request stays open longer) can conflict on `Cargo.lock`
alone. Fix it on your own branch, then push normally:
`scripts/fix-lock-conflict.sh [origin/main]`. It merges the base, keeps your
`Cargo.lock`, changes only the version of the first-party packages to the new
workspace version, checks `cargo metadata --locked --offline`, and commits the
merge. If any other file conflicts, or the lock is still not valid (main changed
dependencies too), it undoes the merge and exits 2 with a reason: stop and answer
NOT DONE with that reason. Do not ask a person to merge `main` into your branch;
once they do, you can no longer push to it.

Record what a move gained with `scripts/measure-build.sh --label "<phase>"`
(rows in `docs/research/crate-boundaries-measurements.md`).

## Known gotchas

1. **No `chatty-gpui::chatty::*` re-exports.** `crates/chatty-gpui/src/chatty/mod.rs`
   used to re-export `auth`, `exporters`, `factories`, `repositories`, `tools`
   from `chatty_core`; those re-exports were removed so call sites import
   `chatty_core::…` directly. If grep finds no definition under
   `chatty-gpui/`, look in `chatty-core/`.
   `scripts/check-no-core-reexports.sh` (in CI) fails the build if they
   come back.

2. **Test parallelism.** See "Test-thread footgun" above: the pdfium
   SIGTRAP is fixed, but CI and `make test` intentionally still pass
   `--test-threads=1` for an unrelated runner flake — that isn't a
   regression to "fix".

3. **WASM plugin prebuild.** The tests that load plugins fail immediately,
   naming the missing path and `make wasm-modules`, if you haven't built
   them on this checkout.

4. **Linux system packages.** GPUI needs a long list of `lib*-dev`
   packages. Run `make setup` (or `scripts/setup-linux.sh`) on a fresh
   machine.

5. **Standalone crates, own lockfiles, wasm32 by default.**
   `crates/hive-billing-sdk/`, `modules/benford/` and
   `crates/chatty-module-sdk/` each declare their own `[workspace]` and
   `Cargo.lock` (intentional) — bump their deps in that lockfile, not the
   root one. `hive-billing-sdk` and `benford` also default to
   `wasm32-wasip2` via their own `.cargo/config.toml`, which has no libtest
   runner, so `cargo test` there needs an explicit host target:
   `cargo test --manifest-path <crate>/Cargo.toml --target x86_64-unknown-linux-gnu`
   (`make test-billing-sdk` / `make test-benford` do this; CI runs the same,
   AGE-600).

6. **The `gpui-globals` feature.** chatty-core types implement
   `gpui::Global` only when this feature is enabled. chatty-gpui enables
   it; chatty-tui does not. If a `Global` impl is missing, add it in
   `crates/chatty-core/src/gpui_globals.rs`.

7. **Sub-agent worktrees.** Delegated workers (`invoke_agent` → `local-agent`
   or a named virtual agent; `sub_agent` was retired in AGE-303) each get their own
   `git worktree` under `<workspace>/.chatty/worktrees/<name>` on a
   `sub-agent/<name>` branch (AGE-314), passed to the child via chatty-tui's
   `--workspace <DIR>` flag. `<name>` is a wish, not a guarantee: if that
   branch or directory already exists in the repository (another root
   process's worker, or a tree left from an earlier run), the first free `<name>-N`
   (from 2) is used instead, and the evidence envelope names the branch actually
   created (AGE-402). Worktrees are left in place after a worker exits
   (never auto-removed) and are excluded via `.git/info/exclude`, not
   `.gitignore` — they won't show in `git status` but can still accumulate
   on disk. In a git repository, a worktree that cannot be created now fails
   the delegation instead of silently sharing the tree; only a workspace
   that isn't a git repo falls back to the old shared-tree behavior. See
   CLAUDE.md.

8. **Large module directories.** Several complex areas have been split
   into sub-module directories (`chat_view/`, `chat_input/`,
   `auto_updater/`, `trace_components/`, `transcript/`, etc.). Start
   with the `mod.rs` and its module-level docstring to scope what you
   need before loading sibling files. The largest single files are
   `message_ops.rs` (~1260 lines) and `main.rs` (~1225 lines).

9. **`rpptx` is pinned to a fork.** The root `Cargo.toml` patches `rpptx`,
   `oxml-layout` and `oxml-pdf` to `boersmamarcel/rdocx` via
   `[patch.crates-io]` (AGE-343/AGE-474) — the published `rpptx = "0.12.1"`
   doesn't compile alongside `usvg` and mishandles real decks. `cargo
   update` will not move it off the fork; don't "fix" the patch block
   without checking whether upstream has actually shipped a release with
   those fixes. See CLAUDE.md.

10. **The agent shell loads the login profile, but still starts
    `--norc --noprofile`.** `shell_service` runs bash on a PTY
    (`chatty-terminal`) and sources `/etc/profile` and the first of
    `~/.bash_profile`/`~/.bash_login`/`~/.profile` in its init, before the
    first prompt (output discarded, `PS1` unset while it runs), so a
    project's conda env or `PATH` additions reach the model's commands.
    Command completion is read from OSC 133 / OSC 6973 marks in the byte
    stream, not printed marker lines. If you're debugging a shell tool
    that behaves differently interactively vs. under the agent, check what
    the login profile does, not `.bashrc` (never sourced). See CLAUDE.md.

## Deeper reading

| Topic | File |
|---|---|
| **System overview (diagrams)** | [`docs/system-overview.md`](docs/system-overview.md) |
| **Component map (diagrams)** | [`docs/component-map.md`](docs/component-map.md) |
| Crate split rationale | [`docs/workspace-crate-split.md`](docs/workspace-crate-split.md) |
| Stream lifecycle | [`docs/stream-manager.md`](docs/stream-manager.md) |
| Entity communication | [`docs/entity-communication.md`](docs/entity-communication.md) |
| Rendering pipeline | [`docs/rendering-system.md`](docs/rendering-system.md) |
| Token budget | [`docs/token-tracking.md`](docs/token-tracking.md) |
| Agent memory | [`docs/agent-memory.md`](docs/agent-memory.md) |
| Agents, specs & A2A | [`docs/agents-and-specs.md`](docs/agents-and-specs.md) |
| WASM plugins | [`docs/plugins.md`](docs/plugins.md) |
| WIT reference | [`docs/wit-reference.md`](docs/wit-reference.md) |
| Debugging the UI and streams | [`docs-site/src/dev/guides/debug.md`](docs-site/src/dev/guides/debug.md) |
| Release process | [`docs/RELEASE_PROCESS.md`](docs/RELEASE_PROCESS.md) |
| Coding patterns & behavior | [`CLAUDE.md`](CLAUDE.md) |

## Cloud VM notes

Build/test/lint/run commands are unchanged — use the `make` targets above.
These are only the non-obvious caveats of a headless cloud build VM.

- **Toolchain.** The workspace is edition 2024 and declares
  `rust-version = "1.94"` in the root `Cargo.toml` (the research crates
  inherit it). If a build fails with `feature edition2024 is required`, the
  VM's default toolchain is too old: run `rustup default stable`. CI uses
  `dtolnay/rust-toolchain@stable`, so it always runs ahead of the declared
  MSRV; if a dependency raises the floor, bump `rust-version` and name the
  dependency in the commit.

- **Use GNU `cc`/`c++`, not clang.** The bundled DuckDB C++ build and the
  desktop binary link fail under the system clang (`fatal error: 'memory'
  file not found`, `unable to find library -lstdc++`). If you see either,
  run `sudo update-alternatives --set cc /usr/bin/gcc` and
  `sudo update-alternatives --set c++ /usr/bin/g++`.

- **The WASM fixtures under `target/wasm-fixtures/` are build output** and
  required by some integration tests; run `make wasm-modules` after a fresh
  checkout.

- **Disk.** A full `--all-features` test build needs about 16 GiB of
  `target/`; see [`docs/build-disk-usage.md`](docs/build-disk-usage.md)
  before running it on a small VM.

- **Running the desktop app headlessly.** The VM has no GPU but software
  Vulkan (Mesa `llvmpipe`/lavapipe) works on the existing X11 display
  (`DISPLAY=:1`). Export `XDG_RUNTIME_DIR` first, e.g.
  `export XDG_RUNTIME_DIR=/tmp/xdg-runtime-$(id -u) && mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"`,
  otherwise X11 window creation fails with `BadMatch`. `chatty-tui` needs
  none of this.

- **No LLM API key is configured.** To chat from either frontend, use a
  local Ollama: `ollama serve` (systemd is not running, so launch it in a
  background/tmux session), `ollama pull qwen2.5:0.5b`, then
  `./target/debug/chatty-tui --ollama http://localhost:11434 --model qwen2.5:0.5b --headless -m "..."`.
  The desktop app auto-detects a running local Ollama and lists its models
  with no configuration.

- **Clippy is clean workspace-wide.** `cargo clippy --workspace --all-features --all-targets -- -D warnings`
  passes (AGE-174). CI added `--all-targets` so tests/benches/examples are
  linted too — without it, lints inside `tests/` go unreported (a finding sat
  unnoticed in `chatty-protocol-gateway`'s e2e test until this was added).
  `make lint`/`make ci` now pass `--all-targets` too (AGE-600), so a clean
  `make lint` matches CI's clippy invocation exactly.

- **Local rustc lints strictly less than CI's.** This VM's default toolchain
  (1.94.1) can be behind the `stable` CI uses (e.g. 1.98.1) — clippy findings
  visible only on newer stable (such as redundant glob imports) can pass
  locally and fail CI. Run `rustup run stable cargo clippy ...` before
  trusting a green local clippy if CI still fails.
