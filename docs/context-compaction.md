# Context compaction

**When to read this:** You need to know what Chatty does to a long conversation
history before it goes to the model, and what `/compact` and auto-summarise change.

Two mechanisms keep a conversation inside the model's context window: the
per-request guard, which never calls the model and runs before every model call of a
turn, and summarisation, which rewrites the persisted history and runs only on demand
or at critical pressure.

```mermaid
flowchart LR
    hist["Conversation history"] --> guard["ContextShaper hook<br/>per model call, in memory"]
    guard --> req["Request to the model"]
    hist -. "/compact, or auto-summarise<br/>at critical pressure" .-> sum["summarize_oldest_half()<br/>one LLM call"]
    sum --> rep["Conversation::replace_history()<br/>persisted"]
    rep --> hist
```

## The per-request guard

Every chat agent carries a `ContextShaper`
(`crates/chatty-core/src/services/context_shaper/`) as a rig `AgentHook`. Before each
model call of a run — the first one and every call after a tool round-trip — the hook
measures the history that call would send and, only when the request would not fit the
model's window, hands rig a shorter history for that one request
(`RequestPatch::history`). The stored conversation is untouched, and a request that fits
goes out byte for byte as recorded, so consecutive requests under budget share their
prompt-cache prefix.

The guard runs inside the tool loop because that is where a turn's context grows: a
headless task is one user turn and up to `max_agent_turns` model calls, each appending a
raw tool result. Before AGE-504 the shaper ran once per user turn, before the stream, and
62 of 165 GAIA trials died mid-loop on `maximum context length is 32768 tokens`.

**Budget.** In tokens, counted with the model's `TokenCounter` (a typed tool's JSON result
counts by its serialized text, which is what the provider bills):

```
context_window − headroom − response_reserve − base − prompt
```

- `context_window`: the model's `max_context_window`; an assumed **32 768** when the model
  has none configured. For `--openai-compat-url` it is what the server's `/v1/models`
  reports (`max_model_len`, `context_length` or `context_window`). When it is not known, a
  `--headless` or `--pipe` run says so on stderr: on a model with more room the assumed
  window makes it compact every few calls.
- `headroom`: a tenth of the window, for what the count cannot see — the chat template's
  per-message wrapping and the gap between the tiktoken estimate and the model's own
  tokenizer (about 2k tokens on a 32k Qwen request with the full tool set).
- `response_reserve`: the model's `max_tokens`, or 4 096.
- `base`: the preamble plus the tool schemas, measured once when the agent is built
  (`calibrate_context_shaper` in `factories/agent_factory/mod.rs`). With the full native
  tool set this is around 16k tokens — the tool block alone is ~52 KB of JSON.
- `prompt`: the message the call is about to send (a user message or the latest tool
  results). It is never shaped.

**Stages.** Applied in order, cheapest information loss first, stopping as soon as the
history fits. The most recent 8 messages are what the model is working with and stay
whole for as long as possible.

| # | Stage | Effect |
|---|-------|--------|
| 0 | Terminal context | Stub every `<terminal_context>` snapshot a desktop user turn carried (AGE-587) but the newest one: `[older terminal snapshot of "…" removed to save context]` |
| 1 | Cap | Stub every tool result over 8 KB outside the tail (`[tool result truncated — N chars]` plus a 200-char preview) |
| 2 | Compact | Replace every tool result outside the tail with a one-liner (`[compacted] …`, 120 chars) |
| 3 | Snip | Keep the first 2 and last 8 messages, replace the middle with one marker; both ends of the cut move off a tool round-trip first (see below) |
| 4 | Cap the tail | Stub, then one-line, tool results inside the tail, oldest first; the last message is never touched |
| 5 | Trim | Drop the tail's messages too, oldest first, a call together with the results answering it; never the latest user message or the last message |

Stages 3 and 5 keep the **latest user message** wherever it is: mid-run it is what the
run is answering, and the head keeps the task's first message. Stage 5 is what fits a new
turn of a long conversation (AGE-994): at turn start the history is every earlier turn,
and its bulk is assistant text — replies, plans, the code a tool call carries — which no
earlier stage shrinks. On a 32k model with the full tool set (~16k of base) the eight
kept tail messages alone could be over the history budget.

A history still over budget after stage 5 (the head, the latest user message and the last
message alone do not fit) is sent as is, with a warning — unless the request then counts
more than the model's *configured* window: that is a certain refusal, so the hook stops the
run with an error saying the conversation does not fit (`ContextShaper::window_overflow`)
and nothing is sent. With only the assumed 32k window it is the provider's call.

**Neither half of a tool round-trip is dropped alone.** Because the guard runs on every
model call of a run, stage 3's cut usually falls inside a live tool loop, where the
message at the tail boundary is a tool result and the one before it is the assistant
`tool_calls` message it answers. Splitting the two is a 400 from every OpenAI-compatible
provider — `messages with role 'tool' must be a response to a preceding message with
'tool_calls'` — on the *request the guard itself builds*. So the kept tail starts no
later than the assistant message issuing the calls it answers, and the kept head ends no
later than the last call the snip still answers; the boundaries only ever move backwards,
keeping a message or two more than asked. A result whose call is nowhere in the history
is left where it is: that history was already malformed, and moving the cut cannot repair
it (AGE-512; the companion repair at recording time is AGE-485).

Both rules live in one validator, `services::enforce_tool_round_trips`, and the guard
runs it on every outgoing request's history — not just the ones it shaped — so a
conversation persisted malformed by anything else is repaired on its way out too
(AGE-513). A history that is already intact is returned untouched, which is what keeps
the byte-for-byte property above. The check takes the ids answered by the request's
`prompt`, which rig passes separately from the history: mid-tool-loop that prompt *is*
the result answering the history's last call, and synthesizing a second answer for it
would be its own 400.

**The one result that can never fit.** The prompt — the latest tool results — is never
shaped, and a single result can be larger than the whole budget (a 237 KB shell dump
was, in the AGE-500 rerun). That is caught where the result is recorded: the same hook's
`on_tool_result` cuts a result over **two fifths of the history budget** (floor 512
tokens) down to the cap, once, with a header saying how much was kept — its head and its
tail, with a marker in the middle saying how many characters are left out and how to read
them (`read_file` with `start_line`/`end_line`, or `grep`/`head`/`tail` in the shell,
AGE-978). The results of one tool round all travel in that one unshaped prompt, so each
is capped at two fifths of the room the round's earlier results left, not of the whole
budget: four parallel 20 KB reads of a data file no longer add up to more than a 32k
window. The cut form is
what the transcript shows, what the conversation persists and what every later request
carries, so the append-only property holds for it too. On a 32k model with the full
tool set that cap is ~4k tokens (~16 KB); on a 200k model it is ~70k tokens and never
bites in practice. Once a run is over budget the tail boundary
moves by one message per call, so requests stop sharing a prefix until it fits again —
the price of not crashing, and what the planned engine below removes.

**A request the provider still refuses (AGE-978).** The count is a tiktoken estimate, and
on some text — rows of digits, which Qwen's tokenizer splits per digit — the model counts far
more. A request refused as over the window (vLLM's `maximum context length is … tokens`,
OpenAI's `context_length_exceeded`, Anthropic's `prompt is too long`, llama.cpp's `exceeds
the available context size`) would end the run, and a hosted worker's whole invocation with
it. The HTTP layer under every provider (`ConnectRetryHttpClient`) instead sends that request
again compacted: its tool results oldest first, each replaced by a one-line stub, until their
text is half what it was (the newest keeps its head and tail if it alone is more), and the
text of its earlier messages halved the same way — every user or assistant message but the
task's first message, the latest user message and the last one (AGE-994: by then the guard has
one-lined the old tool results, so a long conversation's bulk is assistant text). Each refusal
is counted on the agent's guard, which then keeps another tenth of the window as headroom on
every later request (up to three tenths). A request refused again is compacted further and
resent, up to three times; the last refusal fails the turn.

**A leader keeps its workers' results: the results ledger (AGE-941).** For a leader, the
old tool results the stages one-line and snip — and the messages a compaction replaces —
are its workers' answers. In the AGE-937 soak a 32k-window leader with 28 delegations sent
its final call with 88 of 98 messages snipped and every older `invoke_agent` result
one-lined, and wrote its 10-chapter summary table from "reconstructed notes", with figures
no worker produced. So whenever a request goes out shaped or compacted and no longer
carries some delegation's result verbatim, the guard inserts one user message right after
the request's head: the ledger (`services::results_ledger`). It lists those delegations
in order — agent, the task's first line, returned or failed, and a digest of the answer
(its first line, then the lines that carry figures, those stating a result with `=`/`≈`/`→`
first) — and tells the model to take every figure, count and verdict from it or from a
result still shown verbatim, and to write "not recorded" otherwise. Worker text is quoted
on one line with `"`, `\` and control/bidi characters escaped, as data. The ledger is at
most 12 000 characters and a quarter of the history budget; every digest gets the same
allowance, as large as fits, so each delegation keeps its title and leading figures before
any gets more (only past hundreds of delegations are the oldest dropped, with a count).
Room for it is made by shaping again with its size counted against the budget. It is
derived from the recorded history on every request, never persisted, and absent from a
request that goes out as recorded or that drops no delegation result — an ordinary
single-agent run is shaped exactly as before.

## Summarisation

`summarize_oldest_half` (`crates/chatty-core/src/token_budget/summarizer.rs`) takes
the first `len / 2` messages, renders them as a plain-text transcript (non-text
content is described, not embedded), and asks the conversation's own agent for a
dense bullet summary that preserves decisions, code and paths, commands and
outcomes, and open items. The result replaces those messages with one user message:

```
[CONVERSATION SUMMARY — N messages compressed]

- …
```

followed by the untouched second half. `Conversation::replace_history(new_history,
midpoint)` persists it, carrying the kept tail's metadata (traces, attachments,
timestamps, feedback) across. Histories shorter than 4 messages are refused and a
failed LLM call leaves the conversation unchanged.

It is reached from two places:

- **`/compact`** in either frontend (`app_controller/slash_commands.rs`,
  `chatty-tui/src/engine/commands.rs`), which posts an info line with the number of
  messages summarised and the estimated tokens freed.
- **Auto-summarise** on the desktop: after a turn completes and the token snapshot has
  been patched with the provider's actual counts, `finalize_completed_stream` checks
  `TokenTrackingSettings.auto_summarize` (default `false`) and the snapshot's
  `CriticalPressure` status (default 90 % of `max_context_window − response_reserve`),
  and runs the summariser in the background. See
  [token-tracking.md](token-tracking.md) for how the snapshot is computed.

`TokenTrackingSettings.summarization_model_id` is stored but not read, so
summaries always use the conversation's model.

> [!WARNING]
> The midpoint cut ignores exchange boundaries. Tool turns are persisted as rig
> produced them (assistant tool call, user tool result, final text), so a cut can land
> between a tool call and its result; OpenAI-compatible endpoints reject the orphaned
> call on the next request. Prefer `/compact` when the recent history is plain text.

## Planned

A generational compaction engine is designed but not implemented (AGE-248): a trigger on
the token estimate, cuts only at exchange boundaries with the most recent exchanges kept
whole, a structured summary rendered as a collapsible card, summarisation on a
cheaper utility model, compaction events on both frontends, and auto-summarise on by
default. It persists its result, so consecutive requests share a stable prompt-cache
prefix even over budget; the per-request guard stays as the last line of defence
inside a turn.

## Related

- [token-tracking.md](token-tracking.md): the prompt-token estimate that drives the
  critical-pressure trigger.
- [Architecture Notes in CLAUDE.md](https://github.com/boersmamarcel/chatty2/blob/main/CLAUDE.md):
  prompt caching and persisted tool turns.
