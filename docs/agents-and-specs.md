# Agents and specs

**When to read this:** You need to know how a conversation reaches an agent — a remote
A2A service or a local agent spec the broker runs — how `list_agents`, `invoke_agent`
and `/agent` find it, and where the broker and gateway fit.

WASM plugins are not agents: they are tools inside one, and have their own page,
[plugins.md](plugins.md).

## Overview

Chatty supports two kinds of agents that can be invoked during a conversation:

| Agent type | Where it runs | How it's called | Configured in |
|:-----------|:--------------|:----------------|:--------------|
| **Remote A2A** | External HTTP service | Direct HTTP to the remote URL | Settings → Extensions |
| **Local agent** | A `chatty-tui` worker the broker spawns from an agent spec | Via the local Protocol Gateway / broker | Agent specs (`.chatty/agents/`), listed on Settings → Agents |

Both are **unified behind the same tools** (`list_agents`, `invoke_agent`) and the
same **A2A JSON-RPC protocol**, so the LLM does not need to know which kind it is
talking to.

There is **one kind of local agent** (PL-U5): a spec, run by chatty's harness, whether it
came from the workspace, the data directory or the presets. A WASM module is **not** an
agent (PL-D1 option B): it is a plugin, whose tools an agent spec loads into its own
agent ([plugins.md](plugins.md)). No code path lists, routes or invokes a module as an
agent, and `module.toml` refuses the keys that used to say it was one.

### The local roster

The broker serves the **roster**: the specs `module_settings.json`'s `virtual_agents`
names (a `--team` names its own), or — when nothing is declared — `local-agent` and
**every exposed spec of your own** (workspace and data directory) and the built-in
presets, first definition of each name
(`chatty_core::agent_spec::{load_roster, roster_names, exposed_specs}`). So the
`researcher` preset is on the default roster and an agent like any other,
`list_agents` lists it, `invoke_agent` reaches it at `/a2a/researcher`, and
`/agent researcher …` runs it. A spec that names its `callers` (a team-internal worker
such as `crosscheck-writer`) is served for its lead but never offered to a bare root's
`list_agents`/`invoke_agent`. An agent that runs as a named spec (`--agent <spec>`, or a
delegated worker's `--agent-json`, such as the lead `/agent crosscheck-lead` starts) is
offered the whole served roster, callers-only members included; the broker's delegation
policy (`callers`, `delegates_to`) decides which of them it may call (AGE-998). A spec file that does not load is left out of the roster
with a warning; Settings → Agents and `/agents` show it with its error.

On the desktop, "the workspace" a conversation's own `list_agents`/`invoke_agent`/`/agent`
resolve the roster from is its own working directory when it has one, else the shared
default (`chatty_core::agent_spec::roster_workspace`) — the same value the broker itself
resolves from when its gateway (re)builds. A conversation whose own resolved workspace
does not match the workspace the *running* broker was actually built for gets no local
agents rather than one it cannot reach (`roster_workspace_matches`, AGE-719): no broker
running yet is not a disagreement, but a live one built for a different workspace is.

### `/agent` and `/agents`

`/agent <name> <prompt>` resolves `<name>` the same way in both frontends
(`chatty_core::services::agent_command::resolve_agent_command`): an enabled remote A2A
agent after a spec on the local roster (as in `invoke_agent`); otherwise the whole
text is the prompt for the default sub-agent. A remote agent is called over A2A. On both
the desktop and chatty-tui, a spec — and the default sub-agent, as `local-agent` — is a
turn of the conversation handed to that agent through the conversation's own broker
(`TurnInput::delegation`, `chatty_core::session::Delegation`, AGE-744/AGE-747): the model
is not asked, the turn is the one `invoke_agent` call, so the delegation row and its swarm
tree show exactly as for a model-issued call, and a worker that fails or exits ends the
row with its error. It needs the conversation's broker, like `invoke_agent`; the desktop
publishes one whether or not the module runtime is on (AGE-759). There is no
subprocess path: `chatty-tui --agent <name>` is still how you start the terminal app
itself running as that spec, but `/agent` inside a running conversation never shells out
to it. The desktop's lazy broker hands the root its gateway's direct transport
(`LazyGatewayBroker::transport`), as a `--broker` chatty-tui root's does. chatty-tui's `/agents` lists the remote
agents, the roster's specs with model, profile, plugins and grants, and every spec file
the roster leaves out with the reason; the desktop shows the same on **Settings →
Agents**, which also writes specs (PL-U5b, AGE-718): **New spec** (into the workspace's
`.chatty/agents/` or the data dir's `chatty/agents/`), and **Edit** and **Duplicate** per
row. The form covers `[agent]`, `[tools]`, `[[plugins]]`, `[swarm]` and `[budget]`; it
edits the spec it was opened on, so fields it does not show (a plugin's `config` and
`limits`, `agent.think`, `agent.max_tokens`, `swarm.best_of`, the marketplace fields) are
written back unchanged. A save goes through `chatty_core::agent_spec_edit::save_form`:
`AgentSpec::validate` against the configured models, then `AgentSpec::to_toml`; every
error is shown under its field and nothing is written until there are none. A preset is
never written: its Edit saves a copy under the same name in the workspace, which shadows
it; Duplicate picks a free `<name>-copy` name. After a save the page re-reads the specs
and calls `refresh_runtime`, so the broker serves the new spec without a restart. A file
edited by hand shows after **Reload**.

## Remote A2A agents

### Configuration

Remote agents are added under **Settings → Extensions** (listed again on Settings →
Agents) and persisted to `a2a_agents.json` via `A2aJsonRepository`.

**Data model** (`A2aAgentConfig` in `crates/chatty-core/src/settings/models/a2a_store.rs`):

```rust
pub struct A2aAgentConfig {
    pub name: String,           // User-visible name, also the invocation key
    pub url: String,            // Base URL (e.g. "https://hive.dev/a2a/voucher-agent")
    pub api_key: Option<String>,// Optional Bearer token
    pub enabled: bool,          // Toggle on/off
    pub skills: Vec<String>,    // Cached from agent card discovery
    pub allow_private_network: bool, // AGE-806: opt this agent into RFC-1918/CGN/ULA
}
```

Runtime connection status is tracked in `A2aAgentsModel` (a GPUI global) but **not
persisted** — it is refreshed at startup by fetching agent cards.

### Reaching a private network (AGE-806)

Every call goes through the SSRF guard's `GuardedResolver`
(`crates/chatty-core/src/services/ssrf_guard.rs`) with an `AddressPolicy` chosen per
call from `config.allow_private_network` (`A2aClient::http_for`), not once at client
construction: `a2a_peer` (default) or `a2a_peer_with_bypass(true)` (opted in). Both
resolve a name once and check the addresses actually dialed — never a separate
pre-check — so the rebinding protection from AGE-537/AGE-767 holds either way; the
opt-in only widens which addresses the check admits.

With the opt-in, a *name* that resolves into RFC-1918, `100.64.0.0/10` (CGN/Tailscale)
or ULA is admitted, using the same bypass semantics as the browser tool's
per-workspace toggle (`check_public_host_with_bypass`, AGE-459). A configured IP
literal was already admitted unconditionally before this flag existed (the address is
the user's explicit choice, not resolved). Link-local (`169.254.0.0/16`, cloud
metadata, and `fe80::/10`) is refused regardless of the flag, and `localhost` still
means loopback and nothing else. The AGE-756 TLS rule is unchanged: plain `http://`
only ever works for a loopback host string, so a private-network agent reached by name
needs `https://`.

### Protocol

Remote agents implement the [A2A protocol](https://google.github.io/A2A/). Chatty is
an **A2A client** (`crates/chatty-core/src/services/a2a_client/`).

**Agent card discovery** — `GET <base_url>/.well-known/agent.json`, with
`Authorization: Bearer <api_key>` when configured. Chatty reads `name` /
`displayName`, `description`, `skills[].name` (cached into `A2aAgentConfig.skills`)
and `capabilities.streaming`.

**Non-streaming** (`message/send`):

```json
POST <base_url>
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "message/send",
  "params": {
    "message": { "parts": [{ "type": "text", "text": "<prompt>" }] },
    "taskId": "<uuid>"
  }
}
```

Response text is extracted from `result.artifacts[0].parts[0].text`.

**Streaming** (`message/stream`): same body with `"method": "message/stream"`. The
response is an SSE (`text/event-stream`) stream where each event carries a JSON-RPC
result:

```
data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-123","status":{"state":"working"},"final":false}}

data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-123","artifact":{"parts":[{"type":"text","text":"Hello"}],"index":0,"lastChunk":false}}}

data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-123","status":{"state":"completed"},"final":true}}
```

Events are parsed into `A2aStreamEvent`:

| Variant | When |
|:--------|:-----|
| `StatusUpdate { state: "working", message }` | Agent is processing; optional progress text |
| `ArtifactUpdate { text, last_chunk }` | A chunk of the agent's response |
| `StatusUpdate { state: "completed", is_final: true }` | Terminal — stream ends |
| `StatusUpdate { state: "failed", message }` | Terminal — error |

If the server answers with a `Content-Type` other than `text/event-stream`, the client
**falls back** to treating the body as a non-streaming `message/send` response.

## Protocol gateway

The gateway (`chatty-protocol-gateway`) is a local HTTP server on a Unix
socket, never a TCP port (ADR-0021 § 4): `gateway.sock` (the desktop) or
`gateway-<pid>.sock` (a `--broker` leader) in `$XDG_RUNTIME_DIR/chatty-run`,
else `<cache dir>/chatty-run`. That directory is created `0700` and checked
before use (owned by this user, no group or other bits), or the gateway does
not start. Every route requires the per-launch token, which is written to
`gateway.token` (`0600`) beside the socket and never passed in argv. It serves every loaded plugin's tools over MCP
([plugins.md](plugins.md#serving-a-plugin-over-mcp)), and the broker's agents (local
participants and virtual agents) over A2A:

| Method | Path | Protocol | Description |
|:-------|:-----|:---------|:------------|
| `GET` | `/` | — | JSON index of all modules and endpoints |
| `GET` | `/.well-known/agent.json` | A2A | Aggregated agent card (participants and virtual agents) |
| `GET` | `/a2a/{agent}/.well-known/agent.json` | A2A | Per-agent card |
| `POST` | `/a2a/{agent}` | A2A | JSON-RPC: `message/send`, `message/stream`, `tasks/get` |
| `POST` | `/mcp/{module}` | MCP | JSON-RPC: `tools/list`, `tools/call`, `initialize` |
| `GET` | `/mcp/{module}/sse` | MCP | HTTP+SSE transport: the event stream |
| `POST` | `/mcp/{module}/sse?sessionId=…` | MCP | HTTP+SSE transport: a client message (answered on the stream) |

A plugin is served over MCP only, and only when its `[protocols] mcp` is set (otherwise
404). There is no OpenAI route and no A2A route for a plugin: it has tools, not a loop
(PL-U3). Every route refuses a non-loopback `Host` or `Origin` with 403 (DNS
rebinding) and a body over 10 MiB with 413. Each module has its own lock, so a slow
call to one never holds up another; a guest reply over the 1 MiB output cap is a 502.
`tools/call` hands the guest the `arguments` object JSON-encoded once, as
`tool-call-request.arguments-json`. The per-route details are in
[`crates/chatty-protocol-gateway/README.md`](../crates/chatty-protocol-gateway/README.md#what-every-route-enforces).

### A2A via the gateway

`/a2a/{agent}` reaches a local participant or a virtual agent (below); a message's
text parts are all joined into the task's prompt. A module name is never served, and
nothing is forwarded to the hive-runner (PL-H8b); `runner_url` is no longer a setting
and a `hive_settings.json` still carrying it fails to load.

`GET /.well-known/agent.json` returns a gateway-level card
(`{"schema_version": "0.1", "gateway": true, "agents": [...]}`) listing every
registered participant and virtual agent, each with its `origin`. A plugin is never on it.

### Local participants (ADR-0011)

`{agent}` in the A2A routes above also resolves a **local participant**: a
worker process the broker spawned on a connection it made for it, which
published an agent card and answers tasks over that connection. ADR-0011
routes all fleet coordination — local and hosted — through this one broker
rather than through a second fan-out path, so a child process and a hosted
worker are the same thing to an A2A caller. Participants are looked up
**first**, so a live process shadows a virtual agent of the same name.

**The connection is the identity** (ADR-0020, AGE-635). The broker admits a
node, which names it `<spec>-<n>` (`local-coder-0`), creates a `socketpair`
and hands one end to the child at descriptor 3 (`--participant-fd 3`); the
child marks it close-on-exec as `main`'s first statement, so no shell or tool
it starts inherits it. The child's `session.hello` names nothing — its
card's `name` is ignored — and the hello's result tells it its name, scope
and owner. Nothing registers any other way: the shared participant socket
stays bound and refuses every connection (a hello with an `error` for its
id, anything else by closing it), so no local process can take a name the
broker is about to route a task to.

The connection carries newline-delimited JSON, protocol **v3** (ADR-0021 § 1,
one `FrameCodec` per connection): every line is a request
`{"v":3,"id":…,"method":…,"params":…}`, a result `{"v":3,"id":…,"result":…}`,
an error `{"v":3,"id":…,"error":{"kind":…,"message":…}}` or a notification
`{"v":3,"method":…,"params":…}`. Each side numbers its own requests; results,
errors, `req.progress` and `task.event` name the receiver's request, and
`req.cancel` the sender's. The broker sends work as `task.run`; the worker
reports on it with `task.event` (`kind` `status`, `artifact` or `swarm`) and
ends it with the `task.run`'s result, and the broker stops it with
`req.cancel`. A method the peer may not send, a reused in-flight id or a line
that does not decode closes the connection without a reply; a response
naming nothing in flight is dropped. Every payload is typed
(`chatty_fabric::wire`): an unknown field, a duplicate key or an unknown
error `kind` does not decode either. There is no older version to fall back
to. The gateway maps a task's messages onto A2A status and artifact updates.

**Workers call over the same connection (ADR-0020, BI-4, AGE-636).** A
worker's `invoke_agent`, `list_agents` and `send_message` reach local roles
and the broker's directory as requests on its own connection, never over
loopback HTTP:

| Direction | Message | Fields |
|---|---|---|
| worker → broker | `agent.invoke`, `agent.list`, `mailbox.post` requests | `id` (the worker's, never reused on the connection), `params` (none for `agent.list`) |
| broker → worker | `req.progress` notification | `id`, `event` — `{"Admitted": "…"}` once the callee's node is admitted, `{"Step": "read_file"}` for a line about the callee's work, `{"Text": "…"}` for its answer as it streams; an empty `{"Text": ""}` is a heartbeat (AGE-932): the callee's model is still busy, at most once per 30 s. A non-fabric A2A caller ignores the message-less `working` status a heartbeat is on the worker's side, so it only keeps fabric callers (local roles, hosted) alive |
| broker → worker | result | `id`, `result` — for `agent.invoke` `{success, response, error?, metadata?}`, the callee's terminal status as an A2A caller reads it (usage, trace, conversation and evidence ride in `metadata`); for `agent.list` the aggregated card's `agents` array; for `mailbox.post` `{"status":"pending","id":"msg-1"}` or `{"status":"refused","reason":"not_on_tree"}` (see [`send_message`](#send_message)) |
| broker → worker | error | `id`, `error: {kind, …, message}` — the call could not run (`unknown_agent`, `refused`, `spawn_context_refused`, `delegation`, …); the kind's fields ride beside it and `message` is display text only |
| worker → broker | `req.cancel` notification | `id` — the worker withdraws its call, its approval or its question |
| worker → broker | `human.approve` request | `id`, `params: {kind: exec\|write, command_or_path, diff_stat?}` — an approval only the root answers (EN-2a); the result is `"approved"` or `"denied"`. The broker stamps the asker itself and never sends this to a worker |
| worker → broker | `human.ask` request | `id`, `params: {questions: [{id, question, options}], origin?}` — a question (EN-2b); the result is the answers, `[{id, answer, custom}]`, or an error when nobody up the chain answered. The broker stamps the asker itself |
| broker → worker | `human.ask` request | `id` (the broker's), `params: {question, request}` — a callee's question relayed to its caller, `question` the broker's id for it and `request` as the asker sent it, asker stamped; the result is `{"answers": […]}` or `"escalate"` |
| broker → worker | `req.cancel` notification | `id` — the broker withdraws a relayed `human.ask` (or a `task.run`) |

```text
worker → {"v":3,"id":2,"method":"agent.invoke","params":{"agent":"local-reviewer","prompt":"review it","handle":null,"include_trace":false}}
broker → {"v":3,"method":"req.progress","params":{"id":2,"event":{"Step":"read_file"}}}
broker → {"v":3,"id":2,"result":{"success":true,"response":"Looks good.","metadata":{…}}}
```

The call says nothing about its caller: the broker runs it as the node the
connection names (whose endpoint permit it releases, the edge log's `from`), and
writes one edge-log row per `invoke_agent` call when it ends and one `message`
row per `send_message` call (`<data_dir>/chatty/fabric/edges-<pid>.jsonl`;
`list_agents` is a directory read, not an edge, and writes none). Several calls can be in flight in one
task; replies match by `id`, in whatever order the calls finish. A callee
whose task failed is a result with `success: false`, not an `error`, so the
caller renders it exactly as a failed A2A task. When a
worker's connection closes, the broker cancels every call still in flight on
it, which reaps the workers those calls started — so cancelling a leader's
task reaps its whole subtree (invariant 11).

**A question is a request that climbs the caller chain (ADR-0021 § 2, EN-2b,
AGE-771).** A worker's `ask_user` parks its task on a `human.ask` request and
gets the answers as its result. The broker overwrites the request's `asker`
with the connection's admitted name and the chain of the call running it, gives
the question an id of its own (`question-N`), and relays it to whoever made that
call: a calling worker gets it as a broker→worker `human.ask`, the root as
`CallEvent::Ask { id, request }`. A worker has no human, so it answers every
relayed question `escalate`, and the broker forwards the *original* request,
first stamp intact, to the next caller up — the root sees the agent that asked,
never a relayer (`escalated_question_keeps_first_stamp`). The root's
`invoke_agent` asks it on its own clarification store, each question headed by
the stamp and shown literally (`ClarifyingQuestion::forwarded`), and answers with
`Transport::answer(id, answers)`, which reaches only the request that asked. A
question a worker relays from a third-party A2A peer carries that peer's
`origin`, set by `invoke_agent`'s client code through `Transport::ask`, never by
`ask_user`'s arguments. When the asker withdraws its question (`req.cancel`), or
the call running it ends or is cancelled, the broker sends `req.cancel` for the
copy relayed to a worker, or `CallEvent::InputWithdrawn { id }` for one at the
root (`callee_cancel_withdraws_relayed_question`):

```text
leaf   → {"v":3,"id":2,"method":"human.ask","params":{"questions":[{"id":"q1","question":"Which database?","options":[]}]}}
broker → {"v":3,"id":3,"method":"human.ask","params":{"question":"question-1","request":{"questions":[…],"asker":{"agent":"leaf-0","chain":["root","mid","leaf"]}}}}
mid    → {"v":3,"id":3,"result":"escalate"}
broker → {"v":3,"id":2,"result":[{"id":"q1","answer":"SQLite","custom":false}]}
```

**The root sees every nested run (TB-1, AGE-663).** A run a worker's call
starts is nested under the root's delegation. When the root's call is
listening — every root `invoke_agent` over its broker is — the broker sends
that run's `task.run` with `"swarmEvents":true`, and the worker reports its
own turns and tool events as `task.event`s of kind `swarm` beside its usual ones
(`{"v":3,"method":"task.event","params":{"kind":"swarm","id":1,"event":{"kind":"tool_call_started","id":"call-1","name":"read_file"}}}`).
The broker forwards them to the root's call, tagged with
`(root_task_id, node, chain)` from its own task table — never from the event,
whose extra fields are dropped when it is parsed — together with what it reads
off the run's own frames: its text as a byte count (`{"kind":"text","bytes":15}`;
the text itself stays with the run's caller), its usage whole, and its end.
It batches per node and flushes at most once every 250 ms, one batch per node,
the last before the root's result; nothing is forwarded per token. The root's
session emits each batch as `SessionEvent::SwarmEvent` — a view of the tree,
not a bill: the delegation's own progress and usage still arrive as
`SessionEvent::Delegation`. A task nobody forwards gets no `swarm` events, so
its wire is unchanged (`nested_events_reach_the_root_tagged`,
`forwarding_is_bounded`, `worker_cannot_forge_tags`).

**The swarm tree and its ATIF export (TB-2, AGE-664).**
`chatty_core::services::swarm_trace::SwarmTrace` folds a turn's
`SessionEvent`s — the root's own tool calls and usage, and every
`SwarmEvent` batch — into a tree of `AgentNode {name, spec, model, turns,
tool_calls, usage, status}` rooted at the turn. The root's own callee is not
forwarded; it is built from its delegation's progress: its node from
`Started`, its usage from `Finished`, and its tool calls from the step lines
less those its descendants' batches account for (the steps carry the
descendants' too). Its calls carry no id, arguments or result across the hop,
and it is named by its spec until the edge log names its node. A frontend
builds the tree live:
`SwarmTrace::new()`, then `apply(&event)` for each event in order, redrawing
when `revision()` moves. After the turn the broker's edge log rows
(`apply_edge`, or `SwarmTrace::from_edges(rows, events)` in one call) place a
run under the right one of two same-spec siblings and add the calls a worker
had refused as `Refused` nodes. A run reports its usage once, with its own
workers' lines included (AGE-415; each still names its agent's path, AGE-665), so a node's own spend is what it
reported less what its children reported, per model: nobody is billed twice,
and the nodes sum to what the root's conversation records
(`swarm_tree_spend_sums`).

**The full-run ATIF export (AGE-859).** Every delegated task captures its
conversation (RC-0; the broker sets `capture_conversation` on every task).
A nested run's conversation reaches the root as `SwarmItem::Conversation`,
and the root's callee's arrives as `InvokeAgentProgress::Conversation`, sent
just before `Finished`. Neither is ever in the JSON a model sees. The
session's `SwarmTrace` keeps them. `finish_turn` persists the turn's
`AgentRecord`s on its trace under `agents`. `exporters::export_run`, which the
CLI and the desktop share, writes one document. The root conversation's
steps come first, and each agent's steps follow the step that delegated to
it. Every step's `extra.agent` names its agent by path (`root/coder-1`), and
`extra.parent_step` names the delegation step. A worker's steps are its
captured conversation: turns, reasoning, tool calls and results. Its own
usage is its last step's metrics. A conversation over the 32 MiB cap is
replaced by a step with `extra.cut_bytes`, followed by its tool calls from
the trace. A `best_of` step records `extra.best_of` (`chosen`,
`selected_by`, `reason`, `judge`). The agents, with their parents, own usage
(tokens per model, never a price) and status, are in `extra.swarm`. When step
usage does not sum to `final_metrics`, a delegation step has no child
trajectory, or a conversation was cut or never captured,
`extra.incomplete` lists the reasons. `export_swarm` writes the same layout
from a live `SwarmTrace`, and `swarm_tree_from_atif` reads it back into the
same tree (`swarm_atif_round_trip`). Known gap: hosted (Firecracker) workers
do not yet return their conversation to the broker (AGE-854 family).

**Spawn context: sub-leaders use the root broker (ADR-0020 invariants 5–6,
BI-5, AGE-637).** Only a root process starts a broker. A sub-leader — a worker
whose spec delegates in turn — is spawned with no `--broker`, and
`--broker` inside a worker (`--participant-fd`) starts nothing: its calls go
over its connection like any worker's. What its own broker used to decide
travels on the spawn request as a `SpawnContext {workspace_root, base_branch,
roster, verification, endpoint}` (on the `invoke_agent` call's `params` as
`spawn_context`, and on the child's `task.run`). The broker sets it from the
calling node's own context: the node's own worktree and branch and the roster
it was given, with the verification command and endpoint the root's settings
give the agent being spawned. So a sub-leader's worker gets its tree under the
sub-leader's tree, on a branch that starts at the sub-leader's branch, and its
evidence diffs against that branch (`grandchild_branches_from_its_subleader`).
A call that brings a context of its own is clamped: accepted only if
`workspace_root` lies inside the caller's own tree, `base_branch` is the
caller's, `roster` is a subset of the caller's, `verification` is the root's
(or none) and `endpoint` is the root's for that agent. Anything else ends the
call with an `error` of kind `spawn_context_refused`, whose `message` is
`{field, reason}` naming the field (`spawn_context_is_clamped`), so a
`team.json` a model wrote into its worktree cannot loosen anything. A call to
a virtual agent outside the caller's roster is `refused`. Usage folds up both
hops through the root (`usage_folds_across_two_hops`).

A worker **connects before it builds its agent**: `chatty-tui
--participant-fd` says `session.hello`, gets its result, and only then builds the agent
with the connection's transport (`WorkerConnection::transport`,
`AgentBuildContext::fabric_transport`), so its tools hold the connection from
the first turn. The in-process chatty-tui root reaches its own broker the
same way minus the socket: `LazyBroker::transport` hands `invoke_agent` and
`list_agents` a `DirectTransport` into the broker. Remote agents stay on
`A2aClient`. The gateway counts HTTP requests for roles and
the directory (`RouteCounter`); in a swarm of workers both stay at zero
(invariant 4, `no_worker_call_uses_loopback`). The connection is the liveness
signal: closing it deregisters the participant and fails every task it still
owed. A worker's `ask_user` parks its task on a `human.ask` request the broker
relays up the caller chain, and the answers come back as its result (EN-2b). The messages
and the mapping are documented in
[`crates/chatty-protocol-gateway/README.md`](../crates/chatty-protocol-gateway/README.md#local-participants).

The participant path is Unix-only. The hosted transport is Firecracker vsock,
which arrives here as an ordinary stream: both `serve_connection` and
`ParticipantConnection` take any `AsyncRead + AsyncWrite`, so the frames, the
hello and the liveness rule are shared rather than reimplemented
(AGE-307, in `boersmamarcel/hive`; hive moves to v3 with HS-4a, after ADR-0021
step 3).

## LLM-facing tools

`list_agents` and `invoke_agent` are registered by `AgentFactory` in **every**
conversation.

### `list_agents`

The roster (below), filtered to what *this* caller may call and scoped to its
conversation (PL-S1 RO-3, AGE-660). One compact row per agent:

```json
{
  "agents": [
    { "name": "local-coder-0", "origin": "node", "reach": "live", "description": "...", "runs_on": "local" },
    { "name": "local-reviewer", "origin": "local_spec", "reach": "startable", "description": "...", "runs_on": "local", "model": "qwen3:4b", "profile": "reviewer", "plugins": ["benford"] },
    { "name": "voucher-agent", "origin": "remote", "reach": "live", "description": "Remote A2A agent at https://...", "runs_on": "remote_configured" }
  ],
  "total": 3,
  "note": "To invoke an agent, use the `invoke_agent` tool..."
}
```

`origin` is the roster origin; `runs_on` says whose machine it runs on (table below). A
handle's row adds `owner`, `state`, `pending_messages` and `behind_by` (RO-4 fills them
in); a shadowed entry carries `shadowed_by`. An unreachable one carries `reason`.

- **Policy.** An agent built from a spec (`AgentBuildContext::from_spec`) is offered only
  the agents DP-1's `may_call` lets it call: listed in its `swarm.delegates_to`, exposed,
  and allowing it in their `callers`. A node is checked against the spec it runs as
  (`<spec>-<n>`); a name with no spec on disk is a bare spec, exposed to anyone. A root
  with a broker is checked as its broker checks it (`LazyBroker::root_spec`, the spec
  `SpecPolicy::with_root` gets): a `--team` leader or `--agent <spec>` root by that spec,
  a bare root (no spec) not at all — it sees everyone.
- **Scope.** Nodes and handles come only from the caller's `ConversationScope`. A host
  that holds the broker's `Directory` hands the tool a `NodeTable` and nodes are read with
  `in_scope`. Otherwise — the in-process root over its direct handle, a worker over the
  fabric — the nodes are the ones the broker's own `ListAgents` answer names
  (`BrokerNodeSource`): the broker knows which conversation the calling node works for.
  Today it admits every node into its one scope (`ROOT_SCOPE`), so in production every
  conversation served by one broker still sees the same nodes; `BrokerNodeSource` trusts
  the broker's answer until the broker admits nodes per conversation.
- **Byte-stable.** The tool's name, description and schema are constants; the roster only
  appears in the result, never in the tool block or the preamble (ADR-0011 C10,
  `tool_block_is_byte_stable`).

A broker that is off or slow to answer is not an error: the list is then what settings
and spec files know, and the note says the broker did not answer. API key values are
**never exposed** to the LLM.

**The roster read model (PL-S1 RO-1).** `chatty_core::services::roster` is the read
model `list_agents` reads. Five sources feed it, one `RosterSource` each:

| Roster origin | Source | Reach |
|:--|:--|:--|
| `handle` | resumable handles in the caller's swarm (none until RC-3) | `live` or `idle` |
| `node` | running nodes: `Directory::in_scope(caller.scope)`, less ended ones, or the broker's answer | `live`, `idle`, `unreachable` |
| `local_spec` | agent specs, from the spec loader (`load_roster_from`) | `startable` |
| `hosted` | the user's hosted agents (none until PL-S6) | — |
| `remote` | Settings → A2A Agents | `live`, or `unreachable` when disabled |

A name two origins share goes to the higher one, **`handle > node > local_spec > hosted >
remote`** (PL-D4); the loser is still listed, with `shadowed_by` naming the origin that
owns the name. `invoke_agent` and `/agent` resolve a name in the same order: a local spec, then a
configured remote. A configured remote that shares a spec's name is no longer reached. A
node (`<spec>-<n>`) cannot be called by its own name, since routing to one node needs broker
work that does not exist yet: `invoke_agent` refuses it with a hint to call the spec. The one
place `list_agents` departs from PL-D4 follows from that: a remote that shares a name with
only a node owns it, because that is what a call by the name reaches. The broker's cards are cached for 30 s (`LiveCards::TTL`), failures
included: after one failed fetch a node is `unreachable`, with the reason, until a later
fetch succeeds. A startable spec needs no process to be listed.

#### `runs_on` — whose machine it runs on (ADR-0011 C5)

| Origin | Means | Inside the fleet? |
|:-------|:------|:------------------|
| `local` | a process on this machine: a spawned worker running a spec | yes |
| `fleet` | elsewhere in this user's fleet — a leased microVM registering over vsock | yes |
| `remote_configured` | a URL from Settings → A2A Agents: a third party, chosen deliberately | no |
| `discovered` | learned from another agent's card rather than configured | no |

The label is a property of the **registration**, not of the card: a participant
describes itself, and the broker says where it came from, or the label would be worth
nothing. `AgentOrigin` is defined once, in `chatty-fabric`:
`chatty-protocol-gateway` serves it and `chatty-core` reads it, and both depend on
that crate.

Nothing publishes `discovered` yet: chatty has no peer-discovery hop. The label exists
so that one cannot be added without deciding what it means.

### `invoke_agent`

```json
{ "agent": "local-agent", "prompt": "Hello, agent!" }
```

Resolution order: the roster's specs — `local-agent` and the rest, the broker's local
workers (below) — then remote A2A agents. A node name (`<spec>-<n>`) is `NotFound`, with a
hint to call the spec. Any other name is `NotFound`, listing what is available; a plugin's
name is never an agent's. Every path
streams through `A2aClient::send_message_stream()`; progress (`InvokeAgentProgress`) is
forwarded to the UI so the user sees intermediate output while the tool call is in
flight.

**Before a prompt leaves the fleet.** With `warn_on_external_agent` on (execution
settings, off by default), `invoke_agent` says on the progress channel that the prompt
and anything quoted in it are about to go to an agent whose origin is not `local` or
`fleet`, naming the agent, the URL and the origin. It only says so: whether an external
agent should need an allowlist, a one-time confirmation, or nothing at all is a product
decision that has not been made, and this is the hook it will hang from.

**`include_trace`** (AGE-467, default `false`): a leader that delegates the same task to
several workers and wants to judge *how* each one got its answer, not just what it
concluded, sets `include_trace: true` on the call. `InvokeAgentOutput.trace` is then the
worker's compacted tool-call trace — otherwise the field is absent from the JSON the
model sees, so an ordinary delegation costs no more context than it did before this
existed.

**`handle`** (RC-3, AGE-652, optional): keep a local agent's conversation under a name of
the caller's choosing. The first call under a name runs a fresh worker as usual, and the
root broker saves the conversation it captured (RC-0); a later call from the same caller
under the same name spawns another fresh, one-shot worker that restores that conversation
(`task.run`'s `resume`) before its first turn — so the request it sends is the earlier one
plus the new turn, an append-only prefix — and, for an isolated team, attaches it to the
handle's worktree and branch (`worker_tree::attach`) instead of making a new one. Its
evidence is that task's commits only (`task_base..HEAD`, `task_base` recorded when the
worker got the tree), and `InvokeAgentOutput.behind_by` says how many commits the tree's
branch is behind its base. Calls to one handle queue in arrival order, one run at a time.
Handles live in the root broker's memory only, keyed by root conversation and name, and are
bound to the agent they were first used with; a remote agent refuses one. A plain call names
none, and its result carries neither `handle` nor `behind_by`.

Lifecycle (RC-4, AGE-653). One broker serves every conversation on the desktop: the root
names its conversation on its direct handle (`Transport::for_conversation`, from
`AgentBuildContext.conversation_id`), and a node's calls belong to the conversation of the
root call its run hangs from, so another conversation never sees or reaches a handle, even
by name. The owner is whoever started the handle's first task — the root, a node, or another
handle (a handle's worker calls as its handle, so what it starts outlives the worker); only
the owner and its ancestors may task it, decided by the broker gate's handle rule (ADR-0023),
which also records the run's root kind and key, so an `External`-rooted run reaches only its
key's handles. Anyone else gets the typed `not_owner`. A handle ends after 30 min idle, when
its owner drops it (`BrokerCalls::drop_handle`; a node names the run it drops from), or when its owner ends (the plain call whose
worker started it, the owning handle, or the root conversation, `end_conversation`); a ninth
handle in a conversation, or more than 32 MiB of saved conversations, ends the longest-idle
one. An ended handle's conversation is deleted and its worktree and branch stay (ADR-0017);
tasking it is the typed `handle_expired`, rendered to the model, and spawns nothing; the name
stays ended for the rest of that conversation in this root process (a conversation that ends
forgets its names). Two callers that pick the same name in one conversation collide: the
second is `not_owner` unless it is in the first's owner line.
`list_agents`' note says handles do not outlive the root process. The broker also keeps each
task it ran, live or finished within 10 min, for the root's A2A `tasks/get`
(`DirectTransport::tasks_get`), with the handle as the task's `contextId`; the loopback
`/a2a/{agent}` route still refuses roles (BI-7). `list_agents` lists handles with RO-4.

### `send_message`

A worker tells the agent that gave it its task something besides its final
answer (tree messages, TM-1, AGE-654). The tool is registered for **every
worker with a broker-made connection**, a leaf `coder` or `reviewer` with no
`delegates_to` included — it needs an owner, not delegation rights — and every
tool profile allows it. The root has no owner and no tool.

```json
{ "to": "root", "text": "the tests pass; starting on the docs" }
```

It travels as a `send_message` call on the worker's connection and returns at
once: `{"status": "pending", "id": "msg-1"}` or `{"status": "refused",
"reason": …}`. It never starts a run and never interrupts one.

- **Recipient.** The broker reads the sender from the connection and its owner
  from the directory; `to` must be that owner's name. The owner is whoever
  spawned the worker: the node whose `invoke_agent` started it, recorded when
  the broker admits it, or `root` (`ROOT_NAME`) when the root asked. The
  hello's result says which, and the `to` parameter's description repeats it; a
  sub-leader's workers message the sub-leader, never the root past it. A sibling, the sender itself, a name nobody
  has or a node of another conversation is `not_on_tree`; an owner that has
  ended is `recipient_ended`. Messages to a worker's live handles come with
  resumable conversations (RC-3).
- **Bounds.** An accepted message waits on the recipient's
  `chatty_fabric::PendingList`: at most 64 KB per recipient, and at most 8 KB
  per sender per run of the recipient. A message over either bound is
  `over_allowance` — refused whole, never truncated.
- **Delivery** (TM-2, AGE-655) of a message to an owner happens at exactly two
  points, never mid-run:
  appended to the next `invoke_agent` result the recipient receives, as
  `messages: [...]` in `InvokeAgentOutput` (absent when empty; a failed
  delegation lists them after its error), or prepended to the recipient's next
  run — the root's next human turn (`Transport::take_run_messages` via
  `LazyBroker::take_run_messages`, kept in history with the turn), a node's
  next task text. Each message is delivered once, as untrusted data:

  ```
  <message from="local-coder-2" untrusted="true">…</message>
  ```

  with `<` and `>` in the body escaped (`chatty_fabric::wrap_message`). A
  message grants nothing: the recipient's tools, budget and approval policy
  are what they were.
- **Mid-run messages** (TM-5, AGE-750). Two senders reach a *running* agent
  sooner: you, to any agent of your swarm (`/msg <agent> <text>` in chatty-tui,
  or the message box under a running agent's transcript sheet on the desktop),
  and an agent to its own child. The message reaches the recipient at its next
  tool call: the worker takes it between tool rounds (`mailbox.take`) and it
  rides at the end of that round's tool result, wrapped and escaped as above,
  so it is in the next model request and never in one already streaming. If
  the agent makes no further tool call, it opens the agent's next task. It
  grants nothing, and it costs one prompt-cache break (new bytes in the middle
  of the run). Each delivery writes a `message` row with outcome
  `delivered_mid_run`. Sideways messages between siblings stay refused.
- **Drops.** When the recipient ends, what is still waiting for it is dropped,
  one edge-log `message` row per message with outcome `dropped`.
- **Neutral description.** The description says what the tool does and names
  neither relaying nor siblings (golden:
  `crates/chatty-core/src/tools/goldens/send_message_description.txt`): the F3
  gate counts messages that name another worker, and must count demand, not
  instruction.

### `local-agent` — a chatty agent in its own process

`invoke_agent { "agent": "local-agent", "prompt": "…" }` asks the broker for a worker.
The gateway spawns `chatty-tui --participant-fd 3` on a connection it made, the child
says hello, and its turn comes back as A2A status and artifact updates. This is
One fan-out path, a public wire format, and a place to put discovery, budgets and the
ledger.

The child maps its `SessionEvent`s to frames with
`chatty_protocol_gateway::worker::TaskMapper` (the `worker` feature) — tool starts and
finishes become `working` status messages (and so do the steps of anything the child
itself delegated, `InvokeAgentProgress::Step`, so a grandchild's tool calls reach the
leader one line each), assistant text becomes artifact chunks, a model busy with
output nothing renders (reasoning, a tool call's arguments) — its own or a grandchild's —
becomes a `working` status with no message at most once per 30 s, which the broker passes
up as a heartbeat the caller's stall watchdog counts (AGE-932; only a worker's session sends
them, `AgentSession::set_report_liveness(true)` — chatty-tui's participant loop sets it, and
a hosted worker's embedder must too — never a root's), and
the turn's token usage rides in the terminal status's `metadata` under `usage` (A2A has
no usage concept; usage belongs to the ledger). It goes as `lines`, one per model, each
naming its model and carrying tokens and time but no price (AGE-682). The lines already
include whatever the child itself delegated, one line per agent below it with `agent` the
path to it (merged only with lines on the same agent and model, AGE-665), and the
parent's `invoke_agent` folds them into its own conversation as usage lines marked
`delegated_to` — the path, with the child's name in front (`"reviewer/local-coder"`) — priced in `finish_turn` at the model each names — so a leader's
`total_cost` carries the whole tree below it, and the bill follows the bearer (AGE-415). The same terminal status carries a
second, independent key, `trace` (AGE-467): the worker's compacted tool-call trace —
one `### <tool> (ok|FAILED|no result)` block per call it made, with the call's input and
output or error, capped and (past 40 calls or 12 000 characters) trimmed from the middle
— present only when the mapper saw at least one tool call. It rides unconditionally;
whether it reaches the model is `invoke_agent`'s call, gated on `include_trace` (below),
so a plain delegation's wire cost is unchanged. The mapper and the one-task loop around
it live beside the broker's own half of the protocol, not in this crate, because a
microVM's `chatty-server` is a worker too and the parent must not be able to tell the
two apart.
`crates/chatty-tui/src/participant/equivalence.rs` asserts the
parent's tool-call trace carries every tool call the child reported, for every
scripted scenario — how ADR-0011's first kill criterion is checked in CI rather than
by inspection.

A worker's `ask_user` does not end at the worker. It is a `human.ask` request
the broker relays up the caller chain, each worker escalating it, until it
reaches the root's `ask_user` popover with the asking worker named; the answers
come back as the request's result (ADR-0021 § 2, EN-2b). `crates/chatty-tui/src/participant/input_required_chain.rs`
runs a parent → child → grandchild chain over a real socket and asserts the
grandchild's question reaches the parent's popover and its answer comes back.

That chain is carried by `message/stream`. A caller that started the task with
plain `message/send` has a single reply object with no room for a non-terminal
update, so a worker parking under it is asking someone who cannot hear. The
broker ends such a task immediately and quotes the question in the failure,
rather than letting it wait out the worker's clarification timeout (AGE-321) —
the caller learns what was wanted and can ask again over `message/stream`.
Holding the task open for `tasks/get` polling would make non-streaming callers
first-class and is the A2A-shaped answer; it was weighed and not taken, because
it makes the broker stateful for open tasks and every delegation path here
streams.

A worker works in its caller's tree — the conversation's workspace, passed as its
`--workspace` and `cwd` — unless its team asks for isolation (AGE-822): `isolate` in the
`team.json` that claims the agent by name, else `module_settings.team.isolate`. Off by
default; a coding team turns it on. Only then does the embedder hand
the runner a workspace factory, and only then does BI-5's nesting below apply. An
isolated worker runs in its own `git worktree` under the conversation's workspace
(ADR-0012), through `chatty_core::services::worker_tree`: `.chatty/worktrees/<name>`
on branch `sub-agent/<name>`, where `<name>` is the participant name (`local-coder-0`)
unless that branch or directory already exists in the repository — another root
process on the same repository counts its own workers from zero, and a tree left from
an earlier run keeps its branch — in which case it is the first free `<name>-N`
(AGE-402). A sub-leader's worker gets its tree under the sub-leader's, branched from
the sub-leader's branch, and its evidence is measured against that branch (BI-5). The evidence envelope
appended to the worker's answer names the branch actually created. In a repository, a
tree that cannot be made fails the delegation — a repository with no commits yet fails
before anything is made, since its branch is unborn — and only a workspace that is not
a repository runs an isolated team's workers unisolated.

A worker that never started — its tree, its spawn or its hello failed — is a setup
problem only the user can fix (AGE-822). The broker's result for it carries the typed
`worker_start_failed: '<agent>' could not be started: <why>`
(`chatty_fabric::worker_start_failed`); `invoke_agent` turns it into the terminal,
non-retryable `InvokeAgentError::WorkerStartFailed`; the `StopOnWorkerStartFailure` hook
(`services::worker_start`) ends the caller's run at its next model call, with a
**Could not start** card (what failed, what to do) as its answer; a sub-leader's
`TaskMapper` fails its own task with the same typed text, so every caller up the tree
stops; and the desktop draws the card as an error alert. `/agent` checks the same way
before it spawns anything (`agent_command::preflight`): no workspace, or code execution
off, is a card instead of a delegation, and a turn that goes ahead shows its workspace
under the command.

A spent budget ends the whole tree the same way (AGE-903). A model call the endpoint
refuses with `402` and a JSON body naming `budget_exceeded` or `cap_exceeded` (as
`error`, `code` or `error.code`; hive's egress sends `{"error": "cap_exceeded",
"month_to_date": …, "cap_usd": …}`) is `StreamErrorKind::BudgetExhausted`, which no
surface retries or nudges; its message is the typed `budget_exhausted: Budget of $X
spent; …` (`services::budget_stop`). A worker's task fails with it, carrying its
streamed text, usage and captured conversation. `invoke_agent` turns it into the
terminal `InvokeAgentError::BudgetExhausted` with the callee's partial output, refuses
every later delegation of the run, and hangs up on the siblings still running, so the
broker reaps their subtrees (TB-7); its own spend gate refusing a delegation
(`cap_exceeded`, or `budget_spent: usd` from the run's `LocalSpendGate`, DP-3) is the
same stop. The `StopOnBudgetExhausted` hook ends the
caller's run at its next model call, without making it, with a templated final message —
the budget line and what each delegation finished — and a sub-leader's `TaskMapper`
fails its own task with the same typed text, so every caller up the tree stops. No
follow-up prompt (a todo reminder, headless's finalization or announced-step nudges)
goes out after a budget stop.

**Per-endpoint concurrency budget (ADR-0011 C6).** Workers all talk to the same model
server, so the broker holds a semaphore per *endpoint* — the server's base URL, not a
model and not a worker — and a task waits for a slot before a child is spawned. On a
local Ollama, three concurrent workers on one loaded model is not three times the
throughput; it is the fourth request evicting the weights the first three are using.
Waiters are served first come, first served.

**A permit covers a run's model calls, not a worker's whole life (ADR-0020 §3.5,
BI-6).** A run takes its slot just before its worker is spawned and holds it while it
talks to its model. When it calls another agent (`invoke_agent` over its connection),
the broker releases its slot until the call is answered; the result that brings the
run's outstanding calls back to zero waits in the endpoint's queue for a slot before it
is delivered, since that result is what starts the run's next model call. So a
sub-leader and its child on the same budget-1 endpoint both complete: the sub-leader is
not holding the slot its child needs. If the run's caller gives up while that result
waits (a cancel, a deadline), the wait is dropped and the run makes no model call. The
slot is released for good when the worker is reaped. The state machine is
`chatty_fabric::RunPermit` (`Holding → Released{outstanding} → Reacquiring → Holding`)
on `chatty_fabric::EndpointBudget`.

The size, in order: an explicit override in `endpoint_budgets` in `module_settings.json`
(keyed by base URL, e.g. `http://localhost:11434`; no UI yet), then what the provider
reports about itself (`num_parallel` in its `extra_config`, a local Ollama's `OLLAMA_NUM_PARALLEL`
from the environment, or **4** for a hosted API: OpenRouter at its own address, a public host, an
Azure deployment), then `default_endpoint_budget`, which is **1**. Every wait is a
`tracing` event carrying the endpoint, its limit and the queue depth at that moment, so
a budget that is too tight looks like a queue that never empties.

> A server on this machine or the local network (a vLLM behind the OpenRouter-compatible
> type, say) reports nothing and gets the default of 1. Set `num_parallel` on its provider,
> or an `endpoint_budgets` entry, to let a server that batches serve several workers at once.

**Headless leaders need `--broker` (AGE-376).** The wiring above is started by
chatty-gpui's module-settings controller, so only the desktop had a `local-agent` to
delegate to — a `chatty-tui --headless` or `--pipe` leader (and the harness-driven
chatty behind a benchmark, e.g. the Harbor adapter, AGE-285) had none. `chatty-tui
--broker` runs the same gateway and socket in-process: an ephemeral HTTP port, a
participant socket suffixed with this leader's pid (so two headless leaders on one
host never collide), and a `local-agent` `LocalRunner` sized against the same
per-endpoint budget as the desktop. It carries no WASM module registry of its own —
`--broker` exists to make `local-agent` reachable, not to load modules — and it is
valid with `--headless`, `--pipe` and the interactive TUI alike. Workspace isolation is
the same as the desktop's: workers work in `--workspace` (or the persisted workspace),
and a team with `"isolate": true` gives each a `git worktree` there when it is a git
repository. When the turn (or the session) ends the gateway stops
serving; any worker still running is reaped by the runner the same way it always is.
`--broker` never writes module settings: its ephemeral port lives only in this run's
agent-build context, so `/modules` in the same session still saves exactly what was on
disk (AGE-382).

**The broker starts lazily, on first use (BI-2, AGE-634).** Neither host starts the
broker at boot: `--broker`/`--team` (chatty-tui) and the desktop's module settings only
prepare it — a `chatty_core::services::lazy_broker::LazyBroker` — and the
first `list_agents` or `invoke_agent` call is what actually binds its socket and TCP
port, through `LazyBroker::ensure_started`. The desktop prepares one whether or not the
module runtime is on: that switch gates WASM modules only. With it off, the broker's
gateway loads no module and binds no TCP port — the root reaches it over
`LazyBroker::transport` alone — and a broker that fails to start puts its reason in the
`invoke_agent` error (AGE-759). Later calls reuse the same broker
(memoized). A test can read `LazyBroker::bound_addrs()` to see whether anything is
bound yet without triggering a start.

**Named virtual agents (ADR-0011 C10, AGE-377; agent specs, AGE-614).** Every worker
used to be the same: the roster's default model with the leader's tools. A team is now a
list of *agent specs* (below), each published by the broker under its own name with its
own model and tool set. `module_settings.json` names them:

```json
{ "virtual_agents": ["local-coder", "local-reviewer"] }
```

A file that still lists agent objects here (the old `VirtualAgentConfig` shape) fails to
load with an error naming `virtual_agents`; there is no compatibility shim.

**Agent specs (PL-D2, AGE-614).** An agent spec is the one declarative definition of an
agent, the same for a worker, a `--team` leader and `chatty-tui --agent <name>`. TOML on
disk, the same shape as JSON on the wire:

```toml
[agent]
name = "local-reviewer"            # the A2A address, /a2a/{name}
description = "Verifies a worker's branch"
model = "gemma4:26b"               # resolved like --model; absent = the roster's default
preamble = "Verify, do not trust, verdict first. …"
max_tokens = 8192                  # optional output cap per model call; absent = the model's, else none

[tools]
profile = "reviewer"               # coordinator | coder | reviewer | typesetter | web-researcher
disable = ["fetch"]                # tool groups, narrows only
skills = ["coder-reviewer"]        # read_skill names, named in the preamble

[[plugins]]                        # its tools become this agent's (PL-U2)
module = "benford"
version = "^0.2"                   # checked against the module's [module].version
grants = ["llm"]                   # a subset of what it requests; logging is always granted
limits = { max_execution_ms = 5000 }  # lowers the module's [resources], never raises them

[swarm]
delegates_to = ["local-coder"]     # whom it may call (names or * globs); empty = no agent tools
exposed = true                     # others may call it (the default)
callers = ["coder-reviewer-leader"]  # optional: only these may call it

[budget]
max_agent_turns = 30               # 0 = uncapped; the deadline applies
max_duration = "30m"
cap_usd = 2.0                      # per task, the spend gate's cap
max_spawns = 8                     # agents one task may start; only lowers the host's limit
```

A spec is looked up in `<workspace>/.chatty/agents/<name>.toml`, then
`<data_dir>/chatty/agents/<name>.toml` (Linux: `~/.local/share/chatty/agents/`), then the
presets compiled into `crates/chatty-core/agents/`; the first match wins and shadows the
rest (`chatty_core::agent_spec::{load_agent_spec, list_agent_specs}`). Unknown fields are
an error naming the field (`extra_args` is gone), and validation reports every problem at
once: bad name, unknown profile, unknown tool group, bad model reference, duplicate
plugin, bad duration or cap. `AgentBuildContext::from_spec` is the one place a spec
becomes what an agent is built with: the role, the execution settings narrowed by
`disable` and `max_agent_turns` and then gated, the skills line, and the run's
`RunBudget` from `max_agent_turns` and `cap_usd` (a `LocalSpendGate`, see
[token-tracking.md](token-tracking.md#the-local-spend-gate-dp-3)). A worker receives its whole spec on its argv as
`--agent-json <spec>` and builds itself through that same function.

| Field | Meaning |
|-------|---------|
| `agent.name` | The name `invoke_agent` addresses, served at `/a2a/{name}`; lowercase letters, digits, `-`, `_`, and the file's own name. |
| `agent.kind` | Optional. `"team"` or `"agent"`: what the spec says it is. Absent: the reader decides, as before. Nothing in chatty reads it yet, and no rule links it to `swarm.delegates_to`. |
| `agent.model` | Optional. Resolved as `chatty-tui --model` resolves it (id, then name, then a substring of the model identifier). Absent: the roster's default. |
| `agent.preamble` | Optional. The role's standing instructions, appended to the system prompt after the base preamble, before the tool summary. |
| `agent.max_tokens` | Optional, opt-in, at least 1. The output cap every model call of this agent carries (`max_tokens` on the wire), over the model's own `max_tokens` (AGE-936). Absent with no model `max_tokens` either: no cap is sent, as before; chatty has no default cap (a fixed cap counts a thinking model's reasoning too and cuts ordinary calls short). Fitting a call to a hosted task's budget is the egress's job, which may lower a call's `max_tokens` itself. A call that reaches its cap (`finish_reason: length`) is handled: the first tool-free cut-off turn of a run is retried once with feedback; a second is accepted as the answer with `[Note: this answer was cut off at the output limit and may be incomplete.]` appended, and one with no answer at all ends the run as an empty completion, which no surface retries. |
| `tools.profile` | Optional. A named tool profile: `coordinator`, `coder`, `reviewer`, `typesetter` or `web-researcher` — see below. Profiles joined by `+` (`coder+coordinator`), each named once, are their union, in any order (its name is the parts sorted): how a team's derived single agent (TD-1, `team_scorecard::derive_single`) holds every role's tools. |
| `tools.disable` | Optional. Tool groups switched off: `shell`, `fs-read`, `fs-write`, `fetch`, `git`, `code-exec`, `docker-exec`, `ask-user`, `terminal` (`_` works for `-`). Composes with the profile: it can narrow it further, never re-enable a tool the profile excludes. |
| `tools.skills` | Optional. Skills the role is told to `read_skill` before it starts. |
| `swarm.delegates_to` | Optional. The agents it may call, by name or `*` glob (`"*-reviewer"`). Non-empty is what gives an agent `list_agents` and `invoke_agent`, whatever its profile; empty or absent, it has neither (PL-S2 DP-1). |
| `swarm.exposed` | Optional, default `true`. `false`: no other agent may call it. |
| `swarm.rounds` | Optional. `agent` (named in `delegates_to`) and `max` (at least 1): the most rounds of calls to `agent` this agent may run (AGE-910). A round is one model turn that calls `agent`, however many calls it makes side by side; a turn that would open round `max + 1` has each such call refused with `round_limit: …` as its result, without starting the callee. Calls to other agents are not counted. `chatty_core::services::round_limit::RoundLimit` holds it, across the agent's passes. An optional `notes` (a relative workspace directory, e.g. `research-notes`; AGE-1295) has the host keep each typed handoff `agent` returns in `<notes>/<round>-<n>.json` and give the caller a `note` reference in its place (the file, the sub-question, the claim count, the URLs, the open questions); every other callee's prompt then lists the note files (`chatty_core::services::research_notes`). |
| `swarm.team_folder` | Optional, on a team's lead. One plain folder name (`video`; `[A-Za-z0-9._-]`, not starting with `.`) the team's members read and write their files in (ADR-0111). On one machine with one shared folder it changes nothing. A host that runs each member in its own machine (Hive) carries the folder from member to member at the same paths, and in a run of nested teams shares every team's folder with every member of the run (ADR-0112). |
| `swarm.callers` | Optional. When set, only these agents (names or `*` globs) may call it. `chatty_core::services::delegation_policy::may_call` checks both specs: the caller's `delegates_to`, then the callee's `exposed` and `callers`. The broker asks it on every worker's `invoke_agent` before anything is spawned, and on the root's when the root runs as a spec (a `--team` leader, an `--agent <spec>` root; a plain root may call anyone), then refuses a call that closes a cycle or goes deeper than 4 levels below the root; the calling model reads `Error: invoke_agent: not_listed: …`, `cycle: root → a → b → a` or `too_deep: depth 5 > max 4` (PL-S2 DP-2). |
| `budget.max_agent_turns` | Optional. The agent's own turn budget (AGE-440). Absent: an unattended run has no turn cap and a 30-minute time budget. An `AgentSession` whose agent was built from the spec holds a turn to it even when the host's settings cap less tightly or not at all (hive's hosted worker runs on its user's uncapped settings; AGE-992). A run that spends it is not killed: it gets one tool-free call to answer with what it has, and a delegated worker's answer goes to its caller prefixed with `[limit_reached: turns. …]` (`[limit_reached: time. …]` for the deadline), so the caller's `invoke_agent` result says why the answer may be incomplete. |
| `budget.max_duration` | Optional. The wall-clock budget, as `--max-duration` writes it. |
| `budget.max_spawns` | Optional. How many agents one task of this spec may start in total, children of children included. It can only lower the host's own limit; `0` is refused (leave it out for the host's limit). Nothing in chatty reads it yet. |
| `budget.cap_usd` | Optional. Dollars one task may spend before `invoke_agent` refuses to start another delegation (`budget_spent: usd`). |

A called agent runs under the tighter of its own `[budget]` and what its caller has left
(PL-S2 DP-3): `turns = min(max_agent_turns, caller's turns left)`, `deadline = min(now +
max_duration, the chain's deadline)`, `usd = min(cap_usd, caller's dollars left)`, where
what the caller has left counts what it already spent, its callees' usage included. The
broker refuses a call once any of them is used up, before anything is spawned, and stops a
callee still running past its deadline (plus a tenth of the budget, 5 s to 2 min) with a
failed result.
| `plugins` | Optional. WASM modules whose tools this agent runs in-process — see [plugins.md](plugins.md#a-plugins-tools-as-the-agents-own). |

**Roles: a profile and a preamble (ADR-0011 C11, AGE-405).** `tools.disable` removes
whole tool *groups*, which is the wrong grain for a role — a reviewer wants `git_diff`
but not `git_commit`. `tools.profile` names a profile
instead: an allowlist of tool *names*, and the worker's whole tool set. Anything the
profile does not name is dropped, MCP tools included, which is most of the point — a 4B
coder used to be handed 53 tool schemas (~13k tokens) before it could read a file. A
profile only ever removes tools: it cannot turn on a group the execution settings
switched off. A profile does not decide delegation: `list_agents` and `invoke_agent`
come with a non-empty `swarm.delegates_to`, on any profile or none, and no profile removes them.

| Profile | What it can call |
|---------|------------------|
| `coordinator` | The read set below, plus the todo plan (`write_todos`, `verify_completion`) and `git_merge` (AGE-404: how a leader without a shell takes a worker's branch; on a conflict the tool lists the conflicting files and leaves the tree for the leader to report). It does not edit; the `coder-reviewer-leader` preset delegates because its spec lists `local-coder` and `local-reviewer`. |
| `coder` | The read set, plus the filesystem-write tools, the shell, the writing half of git (`git_add`, `git_create_branch`, `git_switch_branch`, `git_commit`, `git_merge`), `execute_code`, the data-query tools (`query_data`, `describe_data`, `profile_data`, `file_structure_detector`), `calculate` (AGE-942), the memory tools (`remember`, `save_skill`, `search_memory`; AGE-456) and, when chatty-core is built with the `excel`/`docx`/`pptx`/`pdf` features, the document tools (`read_docx`, `write_docx`, `read_excel`, `write_excel`, `edit_excel`, `read_pptx`, `write_pptx`, `pdf_extract_text`, `pdf_info`, `pdf_to_image`; AGE-1775) and, with the `archive` feature, the zip tools (`list_archive`, `extract_archive`; AGE-1785: extract a `.zip` into a new folder, then read its files with the document readers). The write ones, `extract_archive` included, still need `filesystem_write_enabled`. |
| `reviewer` | The read set, plus the shell so it can run the tests and the data-query tools (`query_data`, `describe_data`, `profile_data`, `file_structure_detector`) so it can independently re-derive a claimed data-derived value, `calculate` to recompute a figure exactly, and the document readers (`read_docx`, `read_excel`, `read_pptx`, `pdf_extract_text`, `pdf_info`, `pdf_to_image`; AGE-1775) when the features are built, and the zip tools (`list_archive`, `extract_archive`; AGE-1785) with the `archive` feature. No writes, no commits: none of the document writers; `extract_archive` only creates a new folder of the archive's own files, overwrites nothing, and needs `filesystem_write_enabled`. |
| `typesetter` | The read set, plus the filesystem-write tools (for its own workspace: a long text may arrive as a file it fixes in place), `compile_typst` and `calculate` (AGE-946). The only profile with `compile_typst`: a hosted worker's guest image has the Typst compiler in it for every role, so the profile is what decides who may call it. No shell, no git, no code execution. |

The read set every profile starts from is `read_file`, `list_directory`, `glob_search`,
`search_code`, `git_status`, `git_log`, `git_diff` (which takes a `base..head` `range`, so
a reviewer reads `main..sub-agent/<name>` without a shell), `read_skill`, and `ask_user` —
every profile keeps that last one, or a worker could no longer park a question on its leader
(AGE-306). The todo plan is the leader's and the unprofiled main agent's: a worker gets one
bounded task and does not plan it again (AGE-479). The
profiles live in `chatty_core::factories::tool_profile`; a spec (or `chatty-tui --tools`)
naming an unknown profile is refused rather than starting a worker with every tool there is.

`preamble` is the other half of a role: without it a reviewer only knows it is a reviewer
if the leader says so in the task, which is exactly how a reviewer came to approve a
one-line branch on the coder's word. It lands in the worker's system prompt ahead of the
tool summary, and its first sentence goes on the agent's card so the leader can pick by
reading.

An empty or absent list is every exposed spec, `local-agent` first ("The local roster"
above). A role is a spec and
nothing else: `invoke_agent` takes no `model` or `role` parameter, so the
leader's tool schema and prompt prefix are identical whatever the team, and each
agent's card — what `list_agents` shows — says which model it runs, which tool profile or
tool groups it has, and the first sentence of its preamble, so the leader chooses by
reading rather than guessing. Each agent is metered
on the endpoint of *its* model (`chatty_core::services::worker_endpoint`), so a
reviewer on another server does not queue behind the coder, while two agents on one
server share that server's budget. Both frontends build their runners from
`chatty_core::services::virtual_agents::resolve_virtual_agents`; a `--broker` leader
started with `--ollama`, `--openai-compat-url` or `--api-key` forwards those flags to
every child (a Harbor sandbox has no `providers.json` for a child to read), and a
settings-configured desktop leader forwards nothing. Settings → Agents shows the roster
and every spec file; `virtual_agents` in the JSON is how to narrow it.

**The evidence envelope (ADR-0011 C12, AGE-406).** A worker's report is the worker's
account of what it did; the *runner* can say what it actually left behind, and it does.
When a delegated task ends the runner commits the worker's worktree and, before the
caller sees a terminal event, reads the tree back: the branch, how many commits it
carries over the default branch (`main` or `master`, whichever exists), `git diff --stat
<default>..<branch>`, and — when the team declares a verification command — that
command's exit code and last 20 lines, run with the shell in the worktree under a
five-minute timeout. That envelope is appended to the worker's answer as a fenced
`evidence` block and carried, structured, on the terminal status's
`metadata.evidence`, so a trace or Harbor's ATIF reads it without parsing prose. It
replaces the branch hint of AGE-399. A worker that committed nothing gets **no
envelope at all** — a read-only reviewer must never be handed something to merge — and
nothing is ever merged automatically; merge policy belongs to the flow.

The verification command is the team's, not an agent's, and lives next to
`virtual_agents` in `module_settings.json`:

```json
{
  "team": { "verification": "python3 -m unittest discover -s tests -t . -v" }
}
```

| Field | Meaning |
|-------|---------|
| `team.isolate` | Optional, default `false`. Whether each worker of a roster no team claims gets a `git worktree` of its own (AGE-822). |
| `team.verification` | Optional. A shell command the runner runs in each worker's worktree once its task ends, whose exit code and output tail go into the evidence envelope. Absent: the envelope carries branch, commits and diff stat only. |

It is skipped for any agent **whose profile has no shell**: a worker that could not run
commands produced no build, so running the suite in its tree would report the leader's
own state back as the worker's. `tools.profile` and `tools.disable` compose (AGE-452), so
both have to allow it: a `reviewer` runs the suite unless `disable` also names `shell`,
a `coordinator` never does regardless, and with no profile named, `disable` containing
`shell` alone is what skips it. The command is a plain subprocess in a
process group of its own, not one of the agent's tools — the point of the envelope is
that it is the runner's fact and not the worker's account of one — and the timeout
kills that whole group, so a suite that hangs cannot outlive the delegation that
started it.

### Teams

**The team directory (ADR-0011 C13, AGE-407).** Everything above that makes a working
team — the roster in `module_settings.json`, its `team.verification`, the leader's
role, a skill the leader follows and a turn budget in `execution_settings.json` — used
to live in four files and a shell script. A *team directory* is that in one place a
Harbor arm can upload and a run can reproduce: `teams/<id>/team.json` with `SKILL.md`
beside it.

`team.json` is a thin file of agent spec names (AGE-614):

```json
{
  "leader": "coder-reviewer-leader",
  "agents": ["local-coder", "local-reviewer"],
  "verification": "cargo test --all-features -- --test-threads=1",
  "skill": "coder-reviewer",
  "max_agent_turns": 50
}
```

| Field | Meaning |
|-------|---------|
| `leader` | The spec the leader runs as. `--model`, `--tools` and `--preamble` still beat its fields; `--model` also replaces every roster member's model for the run, a pinned one included (`Team::run_roster`, AGE-808). |
| `agents` | The roster, by spec name. Replaces `module_settings.virtual_agents` for the run. |
| `verification` | Optional. The team's verification command (`team.verification` above) for the run. |
| `isolate` | Optional, default `false`. Each worker gets a `git worktree` of its own instead of the conversation's workspace (AGE-822). A coding team sets it; an analysis team works where the user's files are. Copied into `module_settings.team.isolate` for a `--team` run. |
| `skill` | Optional. The skill the leader is told to follow: its first turn opens with `read_skill <skill> and follow it`, plus the verification command when one is declared, since a `coordinator` leader has no shell and can only delegate the check. `read_skill` serves the `SKILL.md` beside `team.json` ahead of the skill directories. |
| `max_agent_turns` | Optional. The leader's turn budget for the run, ahead of the leader spec's own; without either a headless leader has no turn cap and a 30-minute time budget. A worker's budget is its own spec's. |
| `handoffs` | Optional. Role → a JSON Schema its handoff must match, as a path relative to the team directory (see *Typed handoffs* below). |
| `verifier` | Optional. `{ "role": "<roster role>", "verdicts": ["APPROVE", "PASS"] }`: the role whose verdict passes the team's work, and the first words of its answer that do (`verdicts` defaults to `APPROVE` and `PASS`). TD-1's scorecard tags a run `verification_passed_wrong` when that role passed work the runner's check then failed (AGE-1137). A role not in `agents`, or no verdict, fails the load. Absent: every roster role whose tool profile is `reviewer`. |
| `report` | Optional. A path inside the workspace (`research-report.md`) the team writes its report to (AGE-910). When a `--team` run ends, however it ends, headless finishes the file with `chatty_core::services::team_report`: a *Citation check* section listing each cited URL no researcher's note carries, and a *Cost of this run* footer (spend, web searches with the backend the run's search settings serve them with, e.g. `16 (tavily)`, page fetches, wall time, counted from the run's swarm trace). Any host calls the same step: `team_report::finish_team_run` (report text and notes as inputs, no shared filesystem needed; notes in `invoke_agent` results are checked against the team's `handoffs` schemas) or `finish_team_run_in_workspace` (what headless calls) (AGE-1433). The notes are read from the files the leader's `[swarm.rounds] notes` keeps (AGE-1295), and from its history. When the team wrote no report, the leader's last answer and every finished note go there as a partial report; when it did, the run prints the report's opening (title and `## Short answer`) as its answer. An absolute path or one with `..` fails the load. |

A `team.json` in the old shape — a `leader` object, agent objects in `agents` — fails to
load with an error naming the field.

**Typed handoffs (TD-2, AGE-693).** A team can make what one role hands the next
explicit and checkable. `handoffs` names a JSON Schema per roster role:

```json
{
  "leader": "coordinator",
  "agents": ["coder", "reviewer"],
  "handoffs": {
    "coder": "schemas/change.json",
    "reviewer": "schemas/review.json"
  }
}
```

Every schema is read and compiled when the team loads; a missing file, a file that is
not JSON, a schema that does not compile (remote `$ref`s are not fetched), or a role
that is not in `agents` fails `--team` before anything runs. A worker running as a role
with a schema is told the schema with its task and must end its final answer with
exactly one fenced `json` block matching it:

- **valid:** the parsed JSON comes back on the leader's `invoke_agent` result as
  `handoff`;
- **invalid, the first time:** the worker gets one follow-up turn listing the schema
  errors;
- **invalid again:** the task fails and the leader's model sees
  `Error: invoke_agent: handoff_invalid: <role>: <errors>`.

A schema may add read rules, `"x-must-be-read": {"coder": ["files_changed"]}`: each
value of the coder's latest `files_changed` must appear in this role's handoff. The
leader checks them and records a miss as the `handoff_misread` failure tag, with no
retry. A headless `--team` leader's `--usage-file` carries
`handoff_invalid_by_role` (role → invalid answers) and `failure_tags`, and every run that delegates carries `delegated_by_agent` (agent → the tokens it reported), each absent when
empty. A team without `handoffs` behaves exactly as before, down to the bytes on the
worker's socket.

`chatty-tui --team <id>` runs as that team's leader. It implies `--broker`, declares the
roster from the team file (nothing is written back to `module_settings.json`), runs as
the leader's spec (an explicit `--model`/`--tools`/`--preamble` beats it), sets
the turn budget, and opens the first turn with the skill instruction. Valid with
`--headless`, `--pipe` and the interactive TUI. The id is looked up in
`<workspace>/.chatty/teams/<id>/`, then `<data_dir>/chatty/teams/<id>/` (Linux:
`~/.local/share/chatty/teams/`), then the presets compiled into the binary; the first
directory with a `team.json` wins, and a malformed file there is an error rather than a
fall-through to the preset. The specs it names are looked up the same way
as any spec, so a workspace spec shadows the preset one. The loader is
`chatty_core::services::team::load_team`; the presets are
`crates/chatty-core/teams/` and `crates/chatty-core/agents/`.

**Resuming a team task (AGE-922).** A `--headless --team` leader keeps a session record
in `<workspace>/.chatty/team-state/<team-id>.json` (added to the clone's
`.git/info/exclude`): `{"schema":1,"outcome":"running"}` when it starts, then
`outcome` (`completed`, `deadline`, `budget`, `error`), the tail of its answer
(`final_answer`, at most 2000 characters) and its unfinished todos (`open_todos`) when
it ends. A record still saying `running` means the session never reached its end. When
the next leader of that team finds a record, `--resume-brief auto` (the default) opens
its first turn, after the skill instruction and before the task, with a resume brief of
at most 1.5 KB: the checked-out branch, uncommitted paths, the branches not merged into
`main`/`master` (newest six, commits ahead, tip subject), the last outcome, open todos,
the quoted end of the previous answer, and the instruction to finish or merge open work
first and end on the base branch or list the open branches. A workspace without a record
(a first run) gets nothing; `--resume-brief off` skips the brief but still writes the
record. A host that tracks a lease's outcome itself can write the record before
starting the leader, or build the text with
`chatty_core::services::resume_brief::{snapshot_workspace, render_resume_brief}`.

Five presets ship, all **experimental**: teams are supported, and a team becomes a
documented default only after a benchmark shows it beats a single agent (PL-S8). Their
specs name no models. `deep-research` (AGE-910) answers an open question from the web
with a cited report: `deep-research-lead` (`coder+coordinator` without shell, git or
code execution) writes its plan of sub-questions to `research-plan.md` and runs
rounds of `deep-research-web-researcher` (the `web-researcher` profile: the read set,
`search_web`, `fetch`, `calculate`) side by side, at most 4 at once and at most 4 rounds
(`[swarm.rounds]`); each researcher's answer is a note matching `schemas/note.json`
(at most 8 claims, each with its URL, an exact quote and the access date, and 5 open
questions, every field capped so a note stays under 12 KiB). The host keeps each note in
`research-notes/<round>-<n>.json` and the lead gets a reference (`[swarm.rounds] notes`,
AGE-1295), so a compacted lead loses none. `deep-research-writer`
(`coder` without shell, git, code execution or fetch) reads every note file the host lists
in its brief and writes `research-report.md` from the notes only, and `deep-research-checker` (`web-researcher`, thinking off, the
crosscheck judge's pattern) re-fetches the cited pages once and checks the quotes
(`schemas/check.json`, `PASS`/`FAIL`; the team's `verifier`). The team file's
`report` names the report: when a `--team` run ends, headless finishes it with
`chatty_core::services::team_report` — a section listing any cited URL that is in no
note (the notes read from their files), then the run's spend, web searches, page fetches
and wall time counted from the swarm trace — or, when no report was written (a spent
budget, AGE-903), writes the leader's last answer and every finished note there as a
partial report. The run's printed answer is then the report's title and `## Short
answer` section, read from the file, its path, and the lead's last reply. `participant/deep_research.rs` runs it
on the swarm kit's fake model. `analyst-swarm` (EV-1, AGE-668) is an eval preset:
`analyst-swarm-coordinator` (`coordinator`, no plugins) gets a ledger column's numbers
clean from `analyst-swarm-data-coder` (`coder`), has `analyst-swarm-benford-analyst`
(`reviewer` without the shell, the `benford` plugin) audit them, and has
`analyst-swarm-reviewer` (`reviewer`) review the audit; the members are
`callers`-only. Its fixture (`teams/analyst-swarm/fixture/`: `ledger.csv` and the
verdict in `expected.json`) and specs are frozen at their merge
(`the_analyst_swarm_preset_is_frozen` pins their hashes): a prompt change needs a new
preset name. `participant/analyst_swarm.rs` (`analyst_swarm_smoke`) runs it on the swarm
kit's fake model with the real plugin. Besides them, five standalone specs ship: `data-analyst`,
`researcher`, `reviewer`, `typesetter` and `writer`, and the coding and curation teams below. `data-analyst` (AGE-992) answers
questions from the data files in its workspace, quoting the data documentation's definition of
each metric a question names before it computes it (AGE-2182), with the `coder` profile (DuckDB's
`query_data` and friends, `calculate`, code execution), capped at 60 tool turns and 15
minutes per delegation. `typesetter` (AGE-946) assembles the approved texts
it is handed into one Typst document and compiles it with `compile_typst`, fixing compile
errors until it compiles; it is the only preset whose profile has that tool, and it needs a
build with the `math-render` feature.

`video` turns a script into a checked product video. `video-lead` (`coder+coordinator`
without shell, git or code execution) writes `video/shotlist.json`: one entry per shot,
typed `real` (a recorded scene), `stylized` (a clean version of the product screen) or
`stock`, with the numbers it shows as `numbers.json` keys and, for a stylized shot, the
evidence it is backed by. The lead's rule is the honest-demo rule: a stylized shot shows
nothing its evidence does not, a planned feature says "coming", and no number is typed in.
Words on screen are benefit-first, and the lead keeps an "avoid on screen" list of jargon
for the members and the checker. In Hive the lead runs on the host without the input files
or the team folder, so it writes the shot list from its task text and delegates at once.
`video-recorder` (`coder` without git) runs Playwright scene scripts against a demo and
hands back clips with an event log per scene (`schemas/recording.json`); `motion-designer`
(`coder` without git) builds Remotion compositions: camera moves that follow the event
log's element boxes (eased over at least 1.2 s, one element at about 2-3x, held at least
1.5 s), kinetic text, stylized scenes and number cards; `video-editor` (`coder` without
git) cuts the shots, stock, the presenter's voice-over and audible music with captions,
masters to about -16 LUFS (voice) or -14 LUFS (music-led), encodes with ffmpeg, and writes
the checker's frames into `video/out/frames/`, since the checker's `view_image` opens only
files in the workspace and the checker writes nothing. `video-checker` (`reviewer`,
thinking off; the team's `verifier`) looks at those frames and returns `PASS`/`FAIL` with
typed problems (`schemas/check.json`: secret, number, caption, length, evidence, claim,
wording, sound, look) and the checks it only measured (`measured_only`).
Unknown licences are notes and never fail a video. The lead fixes once and checks at most
twice; its report is `video-report.md`. The members need Node, Chromium and ffmpeg where
they run.

For an upbeat product film (music-led, about 30-90 s) the lead skips the shot list and
plans a scene list instead: a title (the product's name and what it is), three to five
task scenes (a short request typed into a chat box, then the recorded real result with a
push-in), one or two trust lines, a build before the music's drop, a wall of results on
the drop, a closer and an end card. `motion-designer` renders it with the film engine,
`chatty-film`: a Python script compiled into Chatty with the Inter font (SIL Open Font
License) and installed under `<data_dir>/chatty/tools/film/` when the team loads; the
presets' `{{film_engine}}` becomes the command that runs it. The engine measures the
song's bars from its kick drum, puts every cut on a downbeat, joins scenes with slanted
colour sweeps, a whip blur or a zoom, keeps one type size, refuses lines too long or held
too short, and masters to -14 LUFS with true peak under -1.5 dB. It needs ffmpeg 6.1 or
later and Python 3 with numpy and Pillow; `chatty-film doctor` checks them and prints the
install command for the user's system, which the team passes on when something is
missing. In a Hive worker the same engine is `hive-film`. A spec run on its own
(the desktop's `/agent video-lead`, or the Team chip) gets the same fill: `AgentBuildContext::from_spec`
calls `team::with_tokens_filled`, so `{{today}}` and `{{film_engine}}` are replaced without `load_team` (AGE-2359).

`deck` turns a brief and `numbers.json` into a checked slide deck, on the video team's
pattern (AGE-2220). `deck-lead` (`coder+coordinator` without shell, git or code execution;
`team_folder = "deck"`) writes `deck/outline.md`: one section per slide with its title, its
one message, at most five bullets and the numbers it shows as `[n:key]` references to
`numbers.json`, never typed in. `deck-writer` (`coder` without git) builds the deck with one
`write_pptx` call (text boxes, bullet lists and tables; no images yet), the numbers filled
in from `numbers.json` and a draft entry marked "(draft)". `deck-checker` (`reviewer`,
thinking off; the team's `verifier`) reads it back with `read_pptx` and returns `PASS`/`FAIL`
with typed problems (`schemas/check.json`: secret, number, title, length, placeholder,
claim, missing). The lead fixes once and checks at most twice; its report is
`deck-report.md`. The writer and checker need a build with the `pptx` feature.

`runway` works out how long a startup's cash lasts over 24 months, in a low, a base and a
high scenario (AGE-2232), on the deck team's pattern. `runway-lead` (`coder+coordinator`
without shell, git or code execution; `team_folder = "runway"`) writes `runway/inputs.json`
(cash and its month, monthly costs by kind, revenue and its growth, hires, funding events,
the currency and the scenarios' growth and cost multipliers); an input the task does not give
becomes a named entry under `assumptions` with its reason, never a silent guess.
`runway-modeler` (`coder` without git) computes the monthly model in code (`execute_code`,
else `python3` through the shell, else `query_data` or `calculate`) and writes
`runway/model.xlsx` with `write_excel` (an Inputs sheet and one sheet per scenario),
`runway/numbers.json` in the deck team's `key, value, unit, claim, draft` shape and
`runway/summary.md`. `runway-checker` (`coder` without git or file writes, so it can run code
but changes nothing; thinking off; the team's `verifier`) recomputes every scenario from the
inputs on its own and returns `PASS`/`FAIL` with typed problems (`schemas/check.json`:
cash_out, number, unlisted, input, missing, secret). Both members carry the same model rules
in their preambles. The lead fixes once and checks at most twice; its report is
`runway/report.md`, with "a planning model, not financial advice". Hosted, the members run
code only where the user's execution settings turn code execution or the shell on; else
they fall back to `calculate`, which every build has.

**The coding team (AGE-957)** is four specs, with no
`team.json`: `/agent coding-lead` or `--agent coding-lead` runs it. It is the first
milestone of the hosted coding swarm (AGE-956: issue, branch, commits, PR).

| Spec | Profile | Role | Budget |
|------|---------|------|--------|
| `coding-lead` | `coordinator` | Reads the task, writes its acceptance criteria, delegates to `coder`, merges the coder's branch (`git_merge`; on hosted the commits are already on the working branch), then requires `tester` `TESTS: PASS` and `code-reviewer` `APPROVE`. When the change adds tests it also asks `tester` for a mutation check (one broken line per new test) and a `MUTATION MISSED` counts as a fix round (AGE-1032). Otherwise it sends the numbered fixes back to `coder`, at most 2 rounds. When the host-side `github` agent is on the roster (hosted runs; hive AGE-958) and the change is done, it takes the change through CI (AGE-1034): `open_or_update_pr` (draft, `Closes <issue>`, `ship:auto` only when the task allows it, the review approved and nothing touches billing, credentials or security, `ci-fix` after a CI fix), `pr_checks` (`wait_secs` 1200, at most twice more on `PENDING`/`NONE`), and on `FAIL` `failing_check_log` per failed check: `CLASS: INFRA` gets one empty-commit rerun per task and no code change, `CLASS: CODE` goes to `coder` word for word, then `tester` and `code-reviewer`. At most 3 CI rounds. Without `github` (local runs) this is skipped and nothing is pushed. It replies `DONE` or `NOT DONE`, with the PR link and last `CHECKS:` line when `github` was used. Edits nothing. Its state lives on the branch (AGE-1048), not in its context: `.chatty/plan.md` (criteria, then steps marked `[ ]`/`[~]`/`[x]` with their commit) and `.chatty/progress.md` (append-only attempts), written by `coder` in the same commits as the work. Every new turn or lease reads them first and continues from the first step not `[x]`; before the PR `coder` removes just those two files in a final commit, so the PR diff holds only the change. `delegates_to = ["coder", "code-reviewer", "tester", "github"]` (a name not on the roster is never reachable) | 50 turns, 150m |
| `coder` | `coder`, less `code-exec` | Smallest change, committed on the current branch with `git_add`/`git_commit`; never creates, switches or merges a branch, never pushes. Leaf, `callers = ["coding-lead"]` | 40 turns, 20m |
| `tester` | `reviewer` (read tools plus the shell, which can write: the tester stays read-only by instruction, not by tool) | Runs the repository's checks: each line of `.chatty/checks`, else the README's test command, else `python -m pytest -q` (a `pytest.ini` or `tests/`) or `cargo test` (a `Cargo.toml`), with `shell_execute`. First line `TESTS: PASS` or `TESTS: FAIL`, then each command's exit code, every test binary's `test result:` line (never just the output tail), the failing output trimmed, and the files changed (`git show --stat HEAD`). No checks or no shell is `TESTS: FAIL`, never a pass. On request it runs a mutation check: breaks the one line the lead names per new test, runs that test, expects it to fail, restores with `git checkout -- <file>` and never commits, and reports `MUTATION CAUGHT` or `MUTATION MISSED` per test (AGE-1032). Leaf, `callers = ["coding-lead"]` | 24 turns, 20m |
| `code-reviewer` | `reviewer` (shell on, read-only by instruction; AGE-1032) | The coding team's reviewer: reads `git_log`/`git_diff`, lists the commit's files with `git show --stat`, may run the tests the change adds or touches through the shell, and checks each acceptance criterion: `APPROVE` or `REQUEST_CHANGES` and numbered fixes. With no shell it reviews by reading. Leaf, exposed. The shared `reviewer` (shell off) is unchanged | 40 turns, 15m |

`coder` and `tester` are `callers = ["coding-lead"]`: only the lead may call them, and a
bare root is not offered them. The lead reaches them without `--team` (`/agent
coding-lead`, `--agent coding-lead`), since an agent that runs as a named spec is offered
the whole served roster (AGE-998). `code-reviewer` is still exposed.

**The curation team (AGE-1053)** is four more specs, also without a `team.json`:
`/agent curator-lead` runs it. It writes the items the coding team takes (design
`work-queues` §3.5): a source (an issue's text, a debrief's action items) becomes zero or
more items in the swarm-ready template, and a failed item (its text, the failure reason,
`.chatty/plan.md` and `progress.md`) becomes a narrower replacement. It writes no code: its
roster has no `coder`, and no member is offered a write, commit or merge tool.

| Spec | Profile | Role | Budget |
|------|---------|------|--------|
| `curator-lead` | `coordinator`, less `git` (so no `git_merge` either) | Rejects a source that plainly asks for no code change (`REJECT`) or needs a human decision first (`ESCALATE`); otherwise delegates to `scout`, then `spec-writer` (small items, split with dependencies; for a replan narrower than the failed item, never the same), then `example-checker`. On anything but `EXAMPLES: OK`, one fix round: `spec-writer` gets the numbered mismatches word for word and `example-checker` checks again; still not OK is `ESCALATE`. It also checks each item has the seven `coding::REQUIRED_SECTIONS` headings. Each item carries `depends-on`, `conflict-keys` and `ship` header lines. Its answer is the `items` outcome grammar below. `delegates_to = ["scout", "spec-writer", "example-checker"]` | 16 turns, 90m |
| `scout` | `reviewer` (shell on, read-only by instruction) | Finds the files, functions and lines an item needs (quoting `file:line`), the test set-up and the check commands (`.chatty/checks`, else the README, else `cargo test -p` plus clippy and fmt); says for each example whether it ran it or only read the code; for a replan reads the failed branch with `git log`/`git show`. `NOTHING FOUND` on the first line when the repository has nothing the source could change. Leaf, exposed | 24 turns, 15m |
| `spec-writer` | `reviewer`, less `shell` (read tools only) | Writes each item as text in its answer, in the template's seven sections named exactly as `REQUIRED_SECTIONS` (a test keeps them equal), every example taken from the scout's findings or the code, between `--- ITEM <id> ---` and `--- END ITEM ---`. Writes no file. Leaf, exposed | 8 turns, 10m |
| `example-checker` | `reviewer` (shell on, read-only by instruction) | Runs every example with the shell when it can (else works it out from the code), and does a dry mutation check: `grep -n -F` confirms each named mutation line exists, and nothing is changed. First line `EXAMPLES: OK`, else `EXAMPLES: MISMATCH` and a numbered list (claim, what the code really gives, the fix); then each claim marked `RAN` or `READ`. Leaf, exposed | 30 turns, 20m |

The `items` grammar, read by `coding::parse_items(answer) -> Result<ParsedItems, ParseItemsError>`
(pure, in `chatty-core`): the first non-empty line is `ITEMS: <n>`, `REJECT: <why>` or
`ESCALATE: <why>` (Markdown bold or heading marks around it are ignored). After
`ITEMS: <n>` come exactly `n` blocks, each a line `--- ITEM <id> ---`, header lines, a
blank line, the item, and a line `--- END ITEM ---`. The headers are
`depends-on: <id>[, <id>]` (optional), `conflict-keys: <path or crate>[, …]` (optional;
without it the first backquoted path of each list line under *Repo and files*) and
`ship: auto|draft` (required; `draft` for billing, credentials or security); keys and the
`ship` value are read in any case, and a fenced code block inside an item is text, so an item
may quote a marker line. A replan adds
one line outside the blocks, `PARTIAL WORK: SOUND` or `PARTIAL WORK: UNSOUND: <why>`:
whether the replacement may start from the failed branch's head. The verdict word is read in
any case and may carry text after a `:`, a `-` or a space (`SOUND: all tests pass` is
`SOUND`); any other word is refused. Other lines outside the blocks are skipped.

`ParsedItems { items: Vec<Item { id, text, depends_on, conflict_keys, ship }>, partial_work:
Option<PartialWork> }`, with `Ship = Auto | Draft` and `PartialWork = Sound | Unsound(why)`.
`REJECT` and `ESCALATE` come back as `ParseItemsError::Rejected(why)` / `Escalated(why)`.
Errors: a count that differs from the blocks, a block with no end marker, a stray end
marker, an empty block, a duplicate id, a missing `ship:`, a malformed or repeated header, a
second or malformed `PARTIAL WORK:` line, and a `depends-on` naming the item itself or an
id not in the same answer. An answer is one self-contained plan: dependencies point only
inside it, and re-pointing a failed item's dependants at its replacements is the queue's
job. Every item the e2e (`participant/curation_team.rs`) gets back passes
`coding::issue_readiness`.

The tester needs the shell group on (`ExecutionSettingsModel::enabled`). A hosted
worker runs on the user's stored execution settings, where the shell and `execute_code`
are off by default, so on hosted the tester can run checks only once the user's
settings turn the shell on, and the guest image has the tools the checks call (hive's
rootfs adds only `git`). `chatty-tui/src/participant/coding_team.rs` runs the whole team on
the swarm kit: a wrong first commit, a real failing check, a fix round, a pass, an
approval, and the result pushed to a bare repository's working branch.

| Team (display name) | Leader | Attempts | Judge |
|------|--------|---------|-------|
| `crosscheck` (Crosscheck) | `crosscheck-lead` | `crosscheck-solver-direct`, `-plan`, `-verify` | `crosscheck-judge` |
| `crosscheck-data` (Crosscheck: Data) | `crosscheck-data-lead` | `crosscheck-data-direct`, `-plan`, `-verify` | `crosscheck-judge` |

Crosscheck (AGE-853) is several independent attempts at one task, and a judge picks the
strongest. The fan-out and the selection are not the leader model's: the leader's spec
declares `[swarm.best_of]` (`solvers`, `judge`, each named in `delegates_to`), which
offers it the `best_of` tool (`chatty_core::tools::best_of_tool`). One `best_of` call
sends the task word for word to every solver at once over the leader's own
`invoke_agent` (with `include_trace`), each its own worker with its own context; they run
in parallel as far as the endpoint budget allows. Each solver ends with `FINAL ANSWER:`.
An attempt whose `evidence` block shows the team's verification command exiting 0 wins
outright; between several passing attempts, or with no verifier, identical normalised
answers need no judge, and otherwise the judge gets the task and every candidate's
answer, reply and trace and names one by number (`schemas/judge.json`: `choice`,
`reason`). The answer returned is the chosen solver's, character for character; a judge
that fails falls back to the most common answer. The result carries a cost line, "3
attempts + judge, N tokens (≈X× a single run)", against the attempts' mean, from the
usage `InvokeAgentOutput::usage` now carries. The judge's spec sets `[agent] think =
false`, which overrides the run's `--think` for that agent. `crosscheck-writer` writes
the answer when the task names a file (the leaders are coordinators). The two teams
differ only in their solvers: Crosscheck: Data's are data analysts that read a
`BRIEF.md` and the data's documentation first and compute with code. A preset whose
`team.json` sets `"experimental": true` is left out of `--team` listings unless named by
its exact id, and running it prints one line pointing at the docs-site's *Crosscheck*
page, which also summarises the measurements (the pre-registrations and run reports are
in harbor-chatty (private), `experiments/reports/`).

```bash
chatty-tui --team crosscheck-data --headless --model <model> \
  -m "What was the average transaction value in March 2023, in EUR?"
```

The `coder-reviewer` team (`coordinator` leader, `local-coder`, `local-reviewer`, its
`SKILL.md`) is a test fixture only, `crates/chatty-tui/tests/fixtures/team-workspace/`:
`spec_golden`'s recorded contexts and the team-mechanics tests load it from there.

**Ollama thinking models as leaders (AGE-400).** A thinking model such as `qwen3`
sometimes writes its tool call inside the thinking channel; Ollama surfaces tool calls
only from content, so the call is lost and the model's answer arrives empty. On a leader
or reviewer that shows up as a delegation chain that stops without a word. The roster
entry's `extra_params.think` is Ollama's per-request `think` switch (`"true"` or
`"false"`, sent as the request's top-level `think` field); set it to `"false"` on any
Ollama model that coordinates or reviews, in `models.json`:

```json
{ "id": "qwen3-14b", "provider_type": "ollama", "model_identifier": "qwen3:14b",
  "extra_params": { "think": "false" } }
```

Absent, Ollama's model default applies. Other providers ignore the key. The desktop's
model dialog has no field for it and rewrites `extra_params` when a model is saved
there, so a model edited in the dialog needs the key put back by hand.
