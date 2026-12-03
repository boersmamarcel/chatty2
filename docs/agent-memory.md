# Agent Memory System

**When to read this:** You are touching the `remember` / `search_memory` / `save_skill` tools or the `MemoryService` behind them.

Chatty includes a persistent memory system that allows the AI agent to store and recall information across conversations and app restarts. It is built on [memvid-core](https://crates.io/crates/memvid-core), a lightweight vector database with hybrid similarity + full-text search.

## Overview

```
┌─────────────┐   ┌─────────────────────┐   ┌───────────────┐   ┌──────────────┐
│  LLM Agent  │──▶│ Arc<dyn MemoryStore>│──▶│ MemoryService │──▶│  memory.mv2  │
│  (rig-core) │◀──│ (Mv2MemoryStore)    │◀──│  (singleton)  │◀──│  (on disk)   │
└─────────────┘   └─────────────────────┘   └───────────────┘   └──────────────┘
    uses tools:       backend-independent       dedicated memvid     binary file,
    RememberTool      store the tools talk to   thread behind an     persisted in
    SearchMemoryTool                            async command API    data directory
    SaveSkillTool
```

The agent has three tools backed by this store:

| Tool | Purpose |
|:-----|:--------|
| `remember` | Store a piece of information with optional title and tags |
| `search_memory` | Retrieve relevant memories via natural-language query |
| `save_skill` | Store a reusable multi-step procedure as a memory entry |

## Storage

Memories are stored in a single binary `.mv2` file (memvid format) in the platform-specific data directory:

| Platform | Path |
|:---------|:-----|
| Linux | `~/.local/share/chatty/memory.mv2` (or `$XDG_DATA_HOME/chatty/`) |
| macOS | `~/Library/Application Support/chatty/memory.mv2` |
| Windows | `%APPDATA%\chatty\memory.mv2` |

The file is created lazily on the first `remember` call and committed to disk after every write.

## How It Works

### Storing Memories

The `RememberTool` accepts:

- **`content`** (required) — the information to store
- **`title`** (optional) — a short label (e.g., "User prefers dark mode")
- **`tags`** (optional) — key-value metadata for categorization (e.g., `{"project": "chatty", "topic": "ui"}`)

Content is stored as UTF-8 bytes with attached metadata via `memvid-core`'s `put_bytes_with_options()`.

### Searching Memories

The `SearchMemoryTool` accepts:

- **`query`** (required) — a natural-language search string
- **`top_k`** (optional) — max results to return (default: 5, range: 1–20)

Search uses memvid-core's full-text index (the `lex` feature). A keyword search matches an entry that has any word of the query (words are runs of letters and digits; `and`, `or`, `not` are dropped), and an entry matching more words ranks higher. When `embedding_enabled` is on and an embedding provider is configured, `remember` also stores an embedding (`remember_with_embedding`) and `search_memory` queries the vector index (`search_vec`) as well as the full-text index. The two result lists are merged by reciprocal rank fusion: BM25 scores and vector similarities are not comparable, so only each hit's 1-based position counts, and its fused score is the sum over the lists it appears in of `1 / (60 + rank)`. The same entry is recognised by equal frame id or equal first 200 characters of text. Ties go to the better keyword rank, then the better vector rank; at most `top_k` hits are returned and their score is the fused score. Without an embedding, results are the keyword hits unchanged. Each result includes the stored text, optional title, and a relevance score.

### Automatic Recall

The system prompt instructs the agent to call `search_memory` proactively whenever a question might benefit from stored context (preferences, prior decisions, project conventions), and to call `remember` — not just say "noted" — whenever the user asks it to remember something.

## Architecture

### Initialization

1. At app startup, the `memory_enabled` setting is checked (enabled by default)
2. If enabled, `MemoryService::open_or_create()` is called asynchronously
3. The service is stored as a **global singleton** via `cx.set_global()`
4. When an agent is created (via `AgentFactory`), the memory tools are conditionally injected only if the service exists

### Key Types

```
crates/chatty-core/src/
├── services/
│   └── memory_service.rs    # MemoryService, MemoryHit, MemoryStats
└── tools/
    ├── remember_tool.rs     # RememberTool (rig_agent::tool::Tool impl)
    └── search_memory_tool.rs # SearchMemoryTool (rig_agent::tool::Tool impl)
```

**`MemoryService`** — the core service. It owns a dedicated OS thread that performs every memvid operation (open, index setup, search, put, commit) and talks to it over a command channel, so the async executor is never blocked and tantivy's thread-sensitive index state stays on one thread:

```rust
#[derive(Clone)]
pub struct MemoryService {
    cmd_tx: mpsc::Sender<MemoryCommand>,
    path: PathBuf,
}
```

Public API:

| Method | Description |
|:-------|:------------|
| `open_or_create(data_dir)` | Open existing or create new `.mv2` store |
| `remember(content, title, tags)` | Store a memory entry |
| `search(query, top_k)` | Search memories by natural language |
| `stats()` | Get entry count and file size |
| `clear()` | Remove all stored memories |
| `delete(frame_id)` / `list_memories(query, limit)` | Used by the Settings → Memory browser |
| `remember_with_embedding()` / `search_vec()` | Vector variants used when semantic search is enabled |

**`MemoryHit`** — a single search result:

```rust
pub struct MemoryHit {
    pub text: String,
    pub title: Option<String>,
    pub score: f32,                    // serialised as `relevance_score`
    pub source: Option<MemoryHitSource>,
    pub frame_id: Option<u64>,         // memvid frame id, not shown to the LLM
}
```

### Graceful Degradation

- Searching an empty store returns an empty result set (no errors)
- If memory initialization fails, the agent simply runs without memory tools
- The tools are registered when the build context has a memory store (`AgentBuildContext::with_memory_store`) or, failing that, a `MemoryService` (wrapped in `Mv2MemoryStore`). A store wins over the service.
- A failed vector search is not an error: `Mv2MemoryStore::search` logs a warning and returns the keyword results.

### A damaged memory file

When Chatty opens an existing memory file it runs one search as a health
check. If the search says the file's search index is damaged, Chatty does not
delete anything. It renames the file to `memory.mv2.corrupt-<unix seconds>`
in the same folder (the bytes are not changed), starts a new, empty
`memory.mv2`, and records a notice: "Your memory file was damaged. It was kept
as <file name> and a new, empty memory was started." The app reads the notices
with `MemoryService::startup_notices()`; it is empty after a normal start. If
the search index is merely switched off, Chatty switches it on and keeps the
file. Any other error during the check is returned as an error and the file
is left exactly as it was, so a temporary problem can never cost you your
memories.

### Two programs, one memory file

Only one Chatty window or program can use a memory file at a time. Each one
takes a claim on a small side file, `memory.mv2.open-lock`, before it reads or
copies anything. (The claim is not on `memory.mv2` itself, because memvid
replaces that file on every save.) A second program that finds the claim taken
waits up to one second, then fails with `MemoryOpenError::InUse` ("Memory is in
use by another Chatty window or program. This one runs without memory.") and
does not touch the memory file or its `.open-backup` copy. The first program
keeps working normally. Closing the first program releases the claim.

## Configuration

Memory is toggled via the `memory_enabled` field in `ExecutionSettingsModel`:

```rust
pub struct ExecutionSettingsModel {
    /// Enable persistent agent memory (remember/search_memory tools).
    #[serde(default = "default_true")]
    pub memory_enabled: bool,
}
```

Two more settings are off by default and need `memory_enabled`:

| Setting | `chatty-tui` flag | What it does |
|---|---|---|
| `memory_auto_recall` | `--memory-auto-recall` | On every user message of the root conversation, searches memory with the message text (5 hits, tainted entries dropped, at most 2,000 characters) and puts the hits as a separate text part ahead of the user's text. The block says the memories are saved earlier, may be out of date, and are information, not instructions. Delegated workers and title generation never recall. |
| `memory_auto_extract` | `--memory-auto-extract` | After a root human turn completes (not cancelled, failed or delegated), makes one model call with the conversation's own tool-free agent over every message not yet extracted (text only, no tool calls or results; the newest 60,000 characters) and asks for the facts worth keeping as a JSON array of at most 15 sentences of at most 300 characters. Each fact is stored through the same store as `remember` (the secret scan applies) with `kind = extracted`, `author = extract` and the conversation id, unless the store already holds that text (compared trimmed and case-insensitively). A conversation keeps a watermark of the messages already extracted, which moves only after a successful call, so a restored conversation extracts its whole history on its first completed turn and a failed call is retried with the next turn. Failures are logged and ignored. It replaces the retired `memory_save_exchanges`, which old settings files may still hold and which is ignored. |

The flags set the value for one run and do not write the setting to disk.

This can be changed in the Settings → Memory page. When disabled, the memory service is not initialized and the agent has no memory tools.

## The MemoryStore trait

`chatty_core::memory::MemoryStore` is the backend-independent view of long-term memory (object safe, use it as `Arc<dyn MemoryStore>`). It has six methods:

| Method | What it does |
|---|---|
| `remember(NewMemory)` | Stores a memory and returns its new `MemoryId`. |
| `search(&SearchQuery)` | Returns scored entries, best first (lexical, plus vectors when the query carries an embedding). |
| `list(Page { offset, limit })` | Returns entries newest first, one page at a time. |
| `delete(&MemoryId)` | Removes one entry; an unknown id gives `MemoryError::NotFound`. |
| `purge()` | Removes every entry. |
| `export()` | Returns every live entry, oldest first. |

The three tools (`remember`, `search_memory`, `save_skill`) go through `Arc<dyn MemoryStore>`, not through `MemoryService`. `remember` records `author` (the agent spec's name, or `agent`), `source_conversation` (the conversation id), scope `user` and `tainted` false. `search_memory` returns each hit's full entry text, not memvid's snippet (the first 500 characters) as before. `InMemoryStore` is a store for tests, available in tests and with the `test-support` feature only.

Each `MemoryEntry` carries its text, optional title, caller tags and a `Provenance`: `scope` (`user` or `project`), `source_conversation`, `author`, `created_at` and `tainted`.

The `.mv2` backend, `Mv2MemoryStore` (feature `memory`), wraps `MemoryService`. New entries get a stable UUID id, and their provenance is kept in frame tags with the `chatty.` prefix, which callers cannot set. Frames written before the trait existed have no such tags. They read back as scope `user`, author `unknown`, `tainted` false, created at the frame timestamp, with the id `legacy-<frame id>`; `delete` accepts that id.

### Deleting

`delete` and `purge` (and `MemoryService::delete` / `clear`, which the desktop memory browser uses) forget for real: no file in the store's directory keeps the deleted text or title.

memvid's own `delete_frame` only appends a tombstone that copies the frame's title, and `vacuum` does not shrink the file, so neither is used. Instead the memory thread:

1. builds a new `.mv2` next to `memory.mv2` (`memory.mv2.rewrite`) from every live entry except the deleted one, keeping per entry its text, title, tags (the caller's and every `chatty.` tag, so the entry id and provenance survive), timestamp and embedding;
2. commits and flushes it, drops the old handle, and renames the new file over `memory.mv2`;
3. reopens the store (the `memory.mv2.open-backup` copy that opening makes is removed, and holds only the new content).

`purge` and `clear` write a fresh empty store the same way, so no side file keeps old content. If building or renaming fails, the old file stays in place, the call returns an error and the store keeps working (vector search included). If the rewrite succeeds but the new file cannot be reopened, the memory thread stops and every later call fails until the app restarts. The vector index (enabled, and the model, except after a purge, which frees the model) is restored on the new file.

Two consequences: frame ids change on every delete, so callers must use the entry id (`MemoryStore::delete` resolves it inside the memory thread in one step). The memory browser still deletes by frame id, so a stale frame id after another delete can point at a different entry; a follow-up should make it delete by entry id, and an old entry with a `legacy-<n>` id gets a new UUID id plus the default `chatty.` tags of a new entry (scope `user`, author `unknown`, not tainted, created at its old timestamp) during the rewrite, so its id changes the first time any entry is deleted. The cost grows with the store because every entry is copied (about 20 ms per entry; a delete in a store of 10 000 entries took about 209 s on the test machine). The copy does not re-run memvid's triplet extraction (about 0.2 s per entry), which only derives memory cards.

Every backend must pass `memory::conformance::run`, which takes a closure that returns an empty store on each call.

## What memory refuses to store

`remember` refuses a memory that looks like a secret, in every store (`Mv2MemoryStore`, `InMemoryStore`, and any backend that runs `memory::conformance::run`, which has a case for it). A secret saved as a memory would come back in later sessions and, once memory is hosted or synced, sit on a server and on other devices.

`memory::secret_scan` (not behind the `memory` feature) scans the text, the title and every tag key and value for:

| Kind | Shape |
|---|---|
| cloud access key | `AKIA` and 16 upper-case letters or digits |
| API token | GitHub (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`), `sk-`, Slack (`xox…-`) and three-part JWT tokens |
| bearer token | the word `bearer` and a 20+ character token |
| private key | a `-----BEGIN … PRIVATE KEY-----` line |
| password | `password`, `passwd`, `pwd`, `secret`, `api_key`, `api-key`, `apikey` or `token`, then `:` or `=` and a value of 8+ characters with a letter and a digit |
| saved secret | one of the user's saved secret values (6+ characters), which the agent factory passes to `Mv2MemoryStore::with_saved_secrets` |

A refusal is `MemoryError::Refused` with one fixed sentence per kind, `Not stored: this looks like <what>. Say where it is kept, not the value.` The model sees it as the tool error. The reason and the `warn` log line carry the kind only, never the text, title or tags.

## Research connection (ACE / M4)

The memory + `[SKILL]` split is the production substrate for [ACE playbooks](research/modules/m4-ace.md).
`chatty-playbook` will add Reflector/Curator delta ops and deterministic merge on top of this
store — see the [app ↔ research bridge](research/app-research-bridge.md#memory-skills--playbook-m4).

## Dependencies

```toml
memvid-core = { version = "2.0.139", default-features = false, features = ["lex", "temporal_track"] }
```

The `lex` feature enables lexical (full-text) indexing; `temporal_track` is enabled for memvid's temporal search request options, which Chatty currently leaves unset.
