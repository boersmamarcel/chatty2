# Terminal interface

**When to read this:** You want to use Chatty from a terminal — interactively, as a one-shot command, or in a pipeline — with the same providers and models as the desktop app.

## Install

| Method | How |
|--------|-----|
| **From the desktop app** | macOS: **Chatty** menu → **Install CLI…**. Linux and Windows: **Settings → General → Install CLI…**. The same spot offers **Reinstall CLI** later |
| **From the release** | The desktop package already contains `chatty-tui` |
| **From source** | Build it yourself: [Build and run](../dev/start/build-and-run.md) |

Where it lands: macOS puts a link in `/usr/local/bin` (you may be asked for an administrator password); Linux copies the binary to `~/.local/bin` — add that folder to your `PATH` if `chatty-tui` is not found; Windows adds the app's install folder to your user `PATH`, so open a new terminal afterwards.

> [!NOTE]
> After a desktop update on Linux, the copy in `~/.local/bin` is refreshed the next time the desktop app launches. `/update` inside `chatty-tui` does the same on demand.

## Modes

| Mode | Command | Use |
|------|---------|-----|
| **Interactive** | `chatty-tui` | Full-screen chat with a model picker, tool picker and approval prompts |
| **Headless** | `chatty-tui --headless -m "question"` | One message in, the answer on stdout — for scripts and [sub-agents](./sub-agents.md) |
| **Pipe** | `cat notes.md \| chatty-tui --pipe` | stdin is the message; the answer goes to stdout |
| **ACP** | `chatty-tui acp` | Serves the [Agent Client Protocol](https://agentclientprotocol.com) on stdin/stdout, so an editor such as Zed or VS Code can run chatty as its agent ([below](#use-chatty-as-an-agent-in-zed-or-vs-code)) |

Useful flags: `--model <id or name>` picks a model (exact id, then name, then substring); `--enable` / `--disable` switch tool groups for this run (`shell`, `fs-read`, `fs-write`, `fetch`, `git`, `code-exec`, `docker-exec`, `ask-user`, `terminal`, `plan`; an unknown name is an error; `plan` is the `write_todos` / `verify_completion` plan tools, off by default for the plain agent, so use `--enable plan` if you want the agent to keep a todo plan), and `--only` runs with exactly the groups named; `--auto-approve` skips every approval prompt ([Security & sandboxing](./security.md)); `--usage-file <path>` writes what a headless or pipe run spent (tokens, model and tool calls, how it ended) to a JSON file ([below](#usage-file)). Full list: [CLI flags](../dev/reference/cli-flags.md).

## Usage file

`chatty-tui --headless --usage-file <PATH> -m "…"` (or `--pipe`) writes what the
run spent to `PATH` as one JSON object; stdout, stderr and the exit code are unchanged. It is
written when the run ends however it ends (including SIGINT/SIGTERM/SIGHUP), and
rewritten after every model call while it runs, so a run killed from outside
leaves its latest totals with `"exit": "running"`. Each write goes through a
temporary file and a rename, so a reader never sees half an object.

```json
{"schema":1,"input_tokens":550,"output_tokens":25,"cache_read_tokens":350,"cache_write_tokens":null,"reasoning_tokens":4,"model_calls":4,"tool_calls":2,"tool_calls_failed":1,"turns":3,"follow_up_passes":2,"duration_ms":18,"exit":"completed","model":"llama3.2"}
```

| Field | Meaning |
|-------|---------|
| `schema` | `1`; bumped only when a field changes meaning or goes away |
| `input_tokens` | Prompt tokens over every model call, cached ones included |
| `output_tokens` | Generated tokens over every model call, reasoning included |
| `cache_read_tokens` | Prompt tokens served from the provider's cache (part of `input_tokens`); `null` when no call reported any |
| `cache_write_tokens` | Prompt tokens written to the provider's cache (part of `input_tokens`); `null` when no call reported any |
| `reasoning_tokens` | Output tokens spent reasoning (part of `output_tokens`); `null` when no call reported any |
| `model_calls` | Model requests that completed and reported usage |
| `tool_calls` | Tool calls the model started |
| `tool_calls_failed` | Those that ended in an error |
| `turns` | Passes: the task, then every prompt the run sent itself |
| `follow_up_passes` | The passes after the task's (stall resumes, retries, nudges, finalizations) |
| `duration_ms` | Wall-clock time since the run started |
| `exit` | `running`, `completed`, `deadline` (the `--max-duration` budget was spent), `error` (non-zero exit) or `cancelled` (a signal) |
| `model` | The model identifier the run used |
| `delegated_by_agent` | Agent name → `input_tokens`, `output_tokens` and `model_calls` its delegations reported (already part of the totals); absent when the run delegated nothing |

Totals are summed per model call across every pass, plus what delegated agents
reported spending; `tool_calls` counts this agent's own calls. A request cut off
mid-stream reports no usage and is not counted.

## Export a conversation

Export a conversation as ATIF, the trajectory format the desktop app also writes, to debug a run.

- `chatty-tui --headless --export-atif <PATH> -m "…"` writes the finished conversation when the run ends, also when it fails or is stopped. `-` writes to stdout.
- `/export [path]` in the interactive TUI exports the current conversation. Without a path it writes `<config dir>/chatty/exports/<conversation-id>.atif.json` and prints where.
- `chatty-tui --export <conversation-id> [--out <PATH>]` exports a saved conversation without running anything.

A run that delegated exports as one tree. Each agent's turns, reasoning, tool calls with their results, and token usage come right after the step that delegated to it. Each step names its agent by path, for example `root/coder-1`, and the delegation step that started it. The agents, their models, spend and final status (completed, failed or stopped) are listed together. `best_of` attempts and the judge sit under the `best_of` step, which records the attempt kept and the judge's reason. If a worker's conversation was over the capture size limit, or a stopped worker left none, the export says so. It does the same when the step token counts do not add up to the run's total.

API keys and your configured secrets are replaced with `[REDACTED]` in every export. Text a tool returned is exported as the tool returned it, so check it before sharing a trajectory. `--save-conversation` is a different file: the restore format, not an analysis export.

## Zero-config quick start

Talk to a running model server without opening the desktop app or storing a key:

```bash
# Ollama (discovers models at localhost:11434; pass a URL for another host)
chatty-tui --ollama
chatty-tui --ollama --model llama3.2

# vLLM, llama.cpp, LM Studio or any OpenAI-compatible server
chatty-tui --openai-compat-url http://localhost:8000
chatty-tui --openai-compat-url http://localhost:8000 --model my-model --api-key sk-...
```

With `--openai-compat-url`, `chatty-tui` reads each model's context window from the server's model list (`max_model_len`, `context_length` or `context_window`). A model you already configured keeps your own window. When the window is not known, a `--headless`, `--pipe` or worker run prints a warning on stderr and assumes 32,768 tokens, which on a larger model makes it summarise its history every few calls; set `max_context_window` for the model in `models.json` to fix that.

Add `--think true` / `--think false` to force a reasoning model's extended-thinking mode on or off for the session — useful here since a zero-config session has no saved model settings to toggle it in otherwise. Works with Ollama and OpenAI-compatible servers that support a reasoning parser (for example vLLM's `--reasoning-parser`).

## Welcome screen and status bar

An empty interactive session shows what is active: model and context window, workspace and git branch, enabled tool groups, internet capabilities (fetch, search, browser, cloud sandbox, MCP) and runtime features (memory, modules, remote agents). MCP, memory and embeddings load in the background — badges show `⟳` (for example `[MCP ⟳]`) and the status bar reads *loading services…* until they are ready.

The status bar always shows the app version, the working directory and the git branch when you are inside a repository, plus the branch's pull request (`#591 open ✓`) when git integration is on. Footer hints switch to `Enter queues · Esc sends now · Ctrl+X Enter after this reply · Ctrl+C stop · Ctrl+Q quit` while a reply streams, and the status line adds `· N queued` once a message is waiting (`· N queued, sent after the next tool call` while the agent can still take it in). Once a provider round-trip has completed, or a second has passed, `streaming` also gets a `· turn 3 · 1:15` suffix — the running turn count and elapsed time — so a long unattended reply still shows it's making progress. A scrollbar appears when the transcript overflows; scrolling up unpins auto-scroll, `End` re-pins it. While the agent works through a multi-step plan, the status bar also shows its position (`●▸○ Plan 1 of 3 · <step title>`), cleared when you send the next message. Once the agent has edited files, a change tray segment (`4 files +58 −4`) tallies every edit made so far in the conversation.

Tool calls in the transcript are folded by default — a single call shows the tool and its main argument on one line, the result trimmed to a few lines with a `… +N lines` marker, and a run of several calls that all succeed collapses further into one counted line (for example `explored 3 files, ran 1 command`). A settled call is one line with a `▸` marker; click it to open its result (`▾`), and click again to close it. The counted line is clickable too and lists the calls it covers. The call still running shows its whole command, wrapped over up to four rows. A command that needed your approval renders inline with its verdict (`Approve [host] <command> — allowed`), and a file edit gets its own stat line (`± path +a −r`). Errors are always shown in full and never folded. Press `Ctrl+R` or run `/verbose` to switch to the full, untrimmed input/output for every tool call; the footer hint shows which mode is active.

A multi-step plan renders as a single card instead — a goal, a progress count and one line per step (pending, in progress, done, blocked, with its reason) — redrawn in place as the plan advances rather than logging each update as its own row. `/verbose` still shows the raw plan tool calls.

## Keys

| Key | Action |
|-----|--------|
| `Enter` | Send |
| `/` | Command picker (`↑/↓`, `Tab` or `Enter`) |
| `@` | File picker (type to filter) |
| `PageUp` / `PageDown`, `Shift+↑/↓`, mouse wheel | Scroll |
| `End` | Jump to the bottom and resume auto-scroll |
| `y` / `n` | Approve or deny a tool prompt |
| `1`-`9` | Pick an option when the agent asks a clarifying question (`ask_user`) |
| `t` | Type a custom answer instead of picking an option |
| `Ctrl+C` | Stop streaming, or quit when idle |
| `Ctrl+Q` | Quit immediately |
| `Ctrl+R` / `/verbose` | Toggle full tool-call payloads on or off |

A pending clarifying question replaces the input row and takes over the
keyboard until answered — `Ctrl+C`/`Ctrl+Q` still work. Multiple questions are
answered one at a time; press `Esc` while typing a custom answer to go back
to the options.

The terminal app has a few commands of its own — `/model`, `/tools`, `/modules`, `/login`, `/logout`, `/update`, `/paste`, `/now`, `/unqueue`, `/export`, `/swarm`, `/msg`, `/stop`, `/quit` — alongside the shared ones. All of them: [slash commands](../dev/reference/slash-commands.md).

While a reply is streaming, only commands that show something or address the running turn work (`/stop`, `/msg`, `/now`, `/unqueue`, `/swarm`, `/agents`, `/context`, `/copy`, `/paste`, `/verbose`, `/quit`). Commands that change the conversation, model, tools or session (such as `/clear`, `/compact`, `/model`, `/tools`) stay in the input with a note that they work when the turn is over; `Ctrl+C` stops the turn.

`/swarm` prints the agent tree for the conversation's latest delegation as an indented list, one row per agent: name, model, status (running, done or failed) and spend. With no delegation yet, it says so.

`/msg <agent> <text>` sends a message to a running agent, by the name `/swarm` shows. The agent reads it at its next tool call rather than waiting for its run to end.

`/stop <agent>` stops one agent of the running swarm, by the name `/swarm` shows, and every agent it started. The rest keeps running, and the agent that called it carries on without it.

`/agents running` lists only the agents still running, one per line: name, conversation, the agents above it, whether it is working or waiting on you (for an approval or an answer), how long it has run, and what it has spent so far. The desktop shows the same list across all conversations (see [sub-agents](sub-agents.md)).

Sending a message while a reply is still streaming doesn't get refused — press `Enter` as usual and it queues (`Queued, will be sent after the next tool call: <text>`). The agent reads it as soon as the tool call it is running returns, before its next step, and carries on with it in mind; your message shows in the transcript where it landed. Tool calls it had planned in the same step but not started yet are skipped with a note, so it sees your message sooner; nothing already done is undone. If the reply ends before that, the message runs as its own turn, in the order you typed. Several waiting messages reach the agent one per step (or all at once with **Hand over all waiting messages at once** in the desktop settings). `Ctrl+X` then `Enter` sends a message after the whole reply only (`Queued #1: <text>`), and turning **Read messages while working** off in the desktop settings makes that the rule. `Esc` (or `Ctrl+Enter` with nothing typed) interrupts the reply, keeping what it did, and sends what is queued right away; `/now <text>` (or `Ctrl+Enter` with text) cancels the running turn and sends `<text>` next. `Up` on an empty input takes the queued messages back for editing, and `/unqueue` takes back the one queued last — until the agent has received it. Up to 5 messages can wait; a sixth is refused. `Ctrl+C` cancels the current turn but leaves the queue as it is — nothing runs until you send (or `/now`) again, which then runs the queue's front first.

Long shell commands can run in the background: the agent asks for it on a build, a test run or a dev server, and `Ctrl+B` moves the agent's running command there yourself (as do `Esc` and `Ctrl+Enter`, which no longer cut a running command off). The call returns at once with a task id, the agent carries on, and the status bar shows `⧗ bg-1 <command> 0:42`. When the command ends, a note with its exit code and the end of its output reaches the agent at its next step, or starts a new reply if it had finished (at most 3 replies in a row start this way; after that the note waits for your next message, and the transcript says so). The output is kept on disk: its first 16 MB and its end. `/bg` lists the tasks and `/bg stop <id>` stops one (its whole process group is killed). Up to 4 run at once; closing the conversation or quitting stops them. `--headless`, `--pipe` and delegated workers run every command in the foreground.

`/send-to-cloud` shows what would go to your Hive account and what stays on this computer, and sends nothing; `/send-to-cloud confirm` sends the conversation, so it keeps running after you close the terminal. If the conversation's model does not run in the cloud, it lists the cloud models; pick one with `/send-to-cloud confirm <model id>`. `/continue-here` brings a cloud conversation (or one another device holds) back to this computer, with the latest messages, and the next reply runs here. Both need the Hive sign-in (`chatty-tui login`). The terminal signs in as `<your computer> (terminal)`, so the desktop app can tell it apart from itself when it says where a conversation runs (an existing sign-in keeps its old name until you sign in again).

`/conversations` lists your saved and cloud conversations, newest first, numbered, with where each runs (`local`, `synced` or `cloud`) and, for a cloud conversation, what its turn is doing (`Running in the cloud`, `Waiting for you`). It needs the Hive sign-in (`chatty-tui login`) to refresh the list from your account; without it, it shows what is saved on this device. `/open <number>` (or an id) opens one: a cloud conversation is read from the server each time it is opened, and if a turn is running there the terminal follows it live, whoever started it. Approvals and questions the cloud run is waiting on appear as the usual `y`/`n` prompt and question popover. A message you send to an open cloud conversation runs on the server, and the conversation is saved on this device after each turn.

`/conversations` lists your saved and cloud conversations, newest first, numbered, with where each runs (`local`, `synced` or `cloud`) and, for a cloud conversation, what its turn is doing (`Running in the cloud`, `Waiting for you`). It needs the Hive sign-in (`chatty-tui login`) to refresh the list from your account; without it, it shows what is saved on this device. `/open <number>` (or an id) opens one: a cloud conversation is read from the server each time it is opened, and if a turn is running there the terminal follows it live, whoever started it. Approvals and questions the cloud run is waiting on appear as the usual `y`/`n` prompt and question popover. A message you send to an open cloud conversation runs on the server, and the conversation is saved on this device after each turn.

Pasting more than 6 lines or 800 characters replaces the pasted text in the input box with a short reference, `[Pasted text #1 +45 lines]`, so a stack trace or log dump doesn't fill the screen — shorter pastes (a URL, a path, a one-line error) are inserted as-is. The model still receives the full text when you send the message. Run `/paste 1` to print a reference's full text back to the transcript. The reference acts as a single character: the cursor steps over it, and backspace at its edge removes the whole thing.

## Use chatty as an agent in Zed or VS Code

`chatty-tui acp` runs chatty as an [Agent Client Protocol](https://agentclientprotocol.com) (ACP) agent, so an editor can use it as its coding agent. Each editor thread is its own chatty conversation, rooted at the folder you have open. It uses your chatty providers, models, tools and MCP servers. Tool calls, the files they touch and the agent's todo plan show up in the editor, and when a tool needs approval the editor asks you with Allow / Deny.

**The command.** The editor starts `chatty-tui` itself, so give it the full path:

- macOS app: `/Applications/chatty.app/Contents/MacOS/chatty-tui`
- Linux: the `chatty-tui` binary inside the AppImage, or one you built
- From source: `cargo build --release -p chatty-tui`, then `target/release/chatty-tui`

Put other flags before `acp`, e.g. `"args": ["--model", "claude-sonnet", "acp"]` or `"args": ["--ollama", "acp"]`.

### Zed

Zed supports ACP agents natively. Open Agent Settings → External Agents → Add Custom Agent, or add this to your settings file:

```json
{
  "agent_servers": {
    "Chatty": {
      "type": "custom",
      "command": "/path/to/chatty-tui",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Then pick **Chatty** in the Agent Panel. `dev: open acp logs` shows the protocol messages; chatty's own log goes to stderr, which Zed writes to its log.

### VS Code

VS Code has no built-in ACP support, and chatty does not appear in Copilot Chat. Install an ACP extension instead, such as [ACP Client](https://marketplace.visualstudio.com/items?itemName=formulahendry.acp-client) (also on [Open VSX](https://open-vsx.org/extension/formulahendry/acp-client) for Cursor and Windsurf), and add chatty to your `settings.json`:

```json
{
  "acp.agents": {
    "Chatty": {
      "command": "/path/to/chatty-tui",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Open the ACP panel in the Activity Bar and click **Chatty** to connect. Keep `acp.autoApprovePermissions` at `ask` so chatty's approval prompts reach you; `allowAll` approves everything. **ACP: Show Protocol Traffic** shows the protocol messages.

### Not supported yet

- The model asking you a clarifying question (`ask-user` is off over ACP).
- MCP servers configured in the editor (chatty uses its own).
- Images in the prompt.
- Reopening an earlier thread or session.
- `--team`.

Other ACP editors should work the same way — JetBrains IDEs and Neovim (CodeCompanion, avante.nvim) among them — but only Zed and VS Code are described here.

## Install a team

`chatty-tui --install-team NAME[@VERSION]` installs a published team from the Hive marketplace, with every spec and locked plugin signature-checked, then exits. See [Install a team from the marketplace](./install-team.md).

## Shared configuration

`chatty-tui` reads the same settings as the desktop app — providers, models, tools, secrets and memory — so run the desktop app once to set things up, or skip that entirely with `--ollama` / `--openai-compat-url`. Where the files live: [Advanced](./advanced.md).

## Next

- [Sub-agents](./sub-agents.md)
- [Getting started](./getting-started.md)
- [Advanced](./advanced.md)
