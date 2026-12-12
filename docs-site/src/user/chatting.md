# Chatting

**When to read this:** You have a model connected and want to know what the chat window can do — rendering, attachments, artifacts, cost tracking, search and themes.

## The composer

- **Model selector** at the bottom switches models mid-conversation; the roster and default come from [Providers & models](./providers-and-models.md).
- Type `/` for the command picker (`↑/↓`, `Enter`). Saved skills appear there with a skill badge. Full list: [slash commands](../dev/reference/slash-commands.md).
- Type `@` to mention a file from the working directory. Hidden files and common build folders (`.git`, `node_modules`, `target`, `dist`, `build`) are skipped.
- **Add attachments** attaches images and PDFs. The buttons only appear for models that accept them.
- **Drag files from the file explorer, or from your computer's file manager or desktop,** onto the composer to add them to your message. The box highlights while you drag over it. Each shows as a chip with **×**. A text file goes in with its text (at most about 8,000 tokens; a longer file is cut, with a note telling the agent to use `read_file` for the rest), a folder as a list of its contents, and an image or PDF the model can read as a normal attachment.
- **Viewing chip:** whatever the artifact panel shows (a file, the browser page or the session review) is named in each message as a short reference, so *make this shorter* says which artifact. A *Viewing: plan.md* chip shows it; click **×** to leave it out until the panel shows something else.
- Dragged files and the viewing reference are saved with the message and show as chips in the transcript, also after a reload. When the context window fills up, files dragged into older messages are dropped first and the newest message keeps its own. If a message is rolled back, its dragged files return to the composer as chips.
- **Team chip** (left of the folder chip) runs the next message with a team of agents instead of one. It lists the built-in teams (Video, Deep research, Deck and more; an *experimental* tag means the team has not been measured against one agent) and the teams you installed. Pick one and press **Send**: the message goes to the team's leader, the same as `/agent <leader> <message>`, and the chip says who works (*Video · 5 agents*). The choice stays for the chat's next messages; pick **No team** to go back to one agent. If you declared a roster yourself (`virtual_agents` in the module settings), picking a team adds its leader and agents there, as installing a team does. The start screen has the same choices as *Try a team* tiles, which also fill in an example prompt.
- **Folder chip** shows the folder this chat works in and its git branch (*chatty2 · main*). Click it for the folders you used recently, or **Choose another folder…**. The **×** beside it goes back to the global working directory: [Agents & tools](./agents-and-tools.md).

## Sending while a reply streams

**Send** (or **Enter**) doesn't wait for the current reply to finish — a message sent mid-stream is queued and appears as its own bubble below the reply in progress, marked "Will be sent after the next tool call", with **×** in front to take it back and **↑** to send it now instead, which cancels the current reply and runs that message next. The agent reads a queued message as soon as the tool call it is running returns and carries on with it in mind: the message moves into the conversation where it landed, and from then on it can't be taken back. Tool calls it had planned in that step but not started are skipped with a note; nothing already done is undone. A message with attachments, or one sent when the reply ends first, runs as its own turn once the reply is done. **Settings → Execution → Read messages while working** off makes every message wait for the whole reply; **Hand over all waiting messages at once** gives several waiting messages to the agent together instead of one per step. Up to 5 messages can queue at once; a sixth is refused with a notice under the queue. **Stop** cancels the reply but leaves anything queued in place — nothing runs until you send again, and that send runs the queued messages first, in order.

### Long commands in the background

The agent can run a long shell command — a build, a test suite, a dev server — in the background: the call returns at once with a task id (`bg-1`), the agent carries on, and you can keep talking to it. While such a command runs, a row under the reply shows it with how long it has been running and a **Stop** button (stopping kills its whole process group). A shell command the agent runs the usual way shows a **Move to background** button while it runs; sending a message with **↑ Send now** also moves a running command to the background instead of cutting it off. When a background command ends, a short note — its exit code and the end of its output — reaches the agent at its next step, or starts a new reply if it had finished (at most 3 replies in a row start this way; after that the note waits for your next message, and a line under the reply says so). The output is kept on disk: its first 16 MB and its end. Up to 4 run at once per conversation, and closing the conversation stops them. Approval and sandbox rules are the same as for any shell command.

The running indicator above the composer grows a "· 84s · turn 11 · 11254 tok" suffix — elapsed time once a second has passed, then the running turn count and this turn's own token total once a round-trip has completed — a way to see a long reply is still making progress now that replies have no default turn cap.

## Rich rendering

Responses render as Markdown with:

- **Syntax-highlighted code** in dozens of languages, with **Copy code** on every block.

  ![Syntax-highlighted code blocks](../assets/animations/codehighlighting.gif)

- **Math** — inline `$...$` and block `$$...$$`, drawn in the theme colour, with **Copy LaTeX**.

  ![Math rendering](../assets/animations/advanced_math_rendering.gif)

- **Mermaid diagrams** from fenced `mermaid` blocks — flowcharts, sequence, class, ER, Gantt and many more — drawn inline in light or dark to match the theme. **Copy Mermaid** copies the source; **Copy as PNG** copies the image.

  ![Mermaid diagram rendering](../assets/animations/mermaid.gif)

- **Image and PDF previews** for attachments and generated files.

Models that think out loud (for example Claude extended thinking) get their reasoning folded into a collapsible section so it stays inspectable without filling the transcript.

## Artifacts

When the agent produces a document, a card appears in the transcript and the file opens in a panel beside the chat:

- **PDFs** the agent typesets, paged in the panel.

  ![PDF artifact](../assets/animations/artifact_pdf.gif)

- **Charts** — bar, line, pie, donut, area and candlestick — drawn natively and theme-aware, with **Copy as PNG**.

  ![Chart artifact](../assets/animations/artifact_chart.gif)

- **Query results** from SQL the agent ran over CSV, Parquet or JSON files in the workspace, shown as a table with the SQL one tab away.

  ![Table artifact](../assets/animations/artifact_table.gif)

- **Markdown documents** the agent wrote, rendered or as source — including any Mermaid diagrams in the file, drawn inline the same way as in chat.

  ![Markdown artifact](../assets/animations/artifact_markdown.gif)

- **PowerPoint decks** the agent writes, rendered as real slide images and paged with Prev/Next, with the extracted text a tab away.

When browser tools are on, a live view of the page the agent is driving docks in the same panel: [Agents & tools](./agents-and-tools.md).

## File explorer

The sidebar doubles as a light IDE over your working directory. A **Chats | Files** toggle sits in the status bar at the bottom of the window, next to the warning/error indicators; switching to Files replaces the conversation list with a tree rooted at your workspace directory (or the current folder if none is set), folders first, and picks up files the agent adds or removes within a couple of seconds without needing a refresh. Switching conversations re-roots the tree to that conversation's own working directory. You can also reach it from the caret next to the artifact button in the titlebar (or the floating button on macOS) — pick **Files**, which expands the sidebar if it's collapsed and switches it to Files mode.

Drag the edge between the sidebar and the chat to resize it — handy for reading long filenames or deeply nested paths in full.

Click a file to open it in the artifact panel, using the same viewers as agent-produced artifacts (Markdown, code, PDF, PowerPoint, images, tables). Right-click a row, the header, or an empty folder for **New file…**, **New folder…**, **Rename…**, **Delete…**, **Reveal in file manager** and **Copy path**. Deleting asks for confirmation first and cannot be undone.

Ctrl/⌘-click a row to add it to a selection, or Shift-click to select a range; the right-click menu then reads **Delete N items…** and **Copy paths** for the whole selection. Drag a selected row onto a folder (or onto the empty area to move it to the workspace root) to move it there — an open file's tab follows it to the new path.

Press **Ctrl/Cmd+P** from anywhere to open **Go to File**, a fuzzy quick-open over every file in the workspace — handy when the sidebar is collapsed or you just want to jump straight to a file. Type to filter, then click or press Enter on a match to open it in the artifact panel.

The Source tab is editable: press **Ctrl/Cmd+S** or click **Save** to write your changes back to disk. An unsaved file shows a dot on its tab; switching tabs keeps your edits, and closing a tab with unsaved changes asks before discarding them.

## Tool-call traces

Every tool call is a collapsible block showing the name, arguments, output, duration and status (success, error or cancelled). File edits get a proper diff — additions green, deletions red, unchanged runs collapsed with *Show N more lines* on large patches. Multi-step work also shows a **To-dos** card that updates in place; see [Agents & tools](./agents-and-tools.md).

## Context window

Long agent runs fill the context quickly. The footer shows:

- **Fill bar** — segments for the system preamble, tool definitions, history and the latest message, coloured green, amber or red as the window fills. It appears once **Max Context Window** is set on the model (**Edit… → Advanced**).
- **Token popover** — hover the bar for per-segment estimates and the provider's input and output counts.
- **`/compact`** — summarises the older half of the history so the run can continue.

## Pull request status

When the workspace is a git checkout whose `origin` is on GitHub, a bar above the composer shows the pull request for the current branch: number, repository, branch, `+added −deleted` and a CI pill listing each check. Click the number, repository or branch to open the PR in your browser; `×` hides the bar until the branch or PR changes.

![Pull request status bar](../assets/animations/pr_status_bar.gif)

The bar follows **Enable Git Integration** in Settings → Code Execution. Private repositories need the GitHub CLI (`gh`) installed and signed in; public ones work without it. No PR, no GitHub remote or no workspace means no bar. The terminal app shows the same thing (`#591 open ✓`) in its status line.

## Conversations, cost and search

- Conversations are stored in a local database on your machine by default.
- Titles are generated automatically. The search icon in the title bar opens **Search conversations…**, which filters the sidebar as you type.
- Each conversation's **⋯** menu has **Download**, which saves the transcript as a Markdown file, **Send to the cloud…** (or **Continue on this device…**) when you are signed in to Hive, and **Delete**.

**Cloud conversations.** Once you are signed in to Hive (**Settings → Extensions → Hive**), conversations that run on a `chatty-server` are listed in the sidebar and kept in step with it every 30 seconds and when the window is activated. A mark on each one shows its state: running, waiting for you, done or failed (done and failed clear when you open it). Opening one fetches a stale copy first and follows a run in progress live, so you can watch it, stop it, or queue a message as with a local turn. If the server's model is not on this device, the conversation opens on any local model as a stand-in; its turns never use it. When a run waits for approval or an answer, the usual approval and question cards appear, titled with the agent that asks; answering one that was already answered elsewhere shows "Already answered elsewhere." and removes it. If a connector needs you to sign in, the card says "Sign in to <connector> to continue" and its button opens the connectors page of your Hive site in the browser.

**Files and pushes.** When you send a message with attachments in a cloud conversation, the files are uploaded to your Hive account first, and each file is uploaded only once. Opening a cloud conversation downloads any files it lists that this device does not have yet. A synced conversation that this device holds is pushed to your account after each finished turn, in the background, so a turn never waits on the network. If you are offline or signed out, the push stays queued and is retried on the next 30-second sync or when the window is activated. If the account's copy has changed elsewhere, Chatty pulls it first and then pushes again; it never overwrites. If another device has taken the conversation over, you see "Continued on <device>" and this device stops pushing it. Conversations that are local only make no requests.

**Notifications.** A cloud conversation that finishes ("Finished: <title>") or starts waiting for you ("<title> is waiting for you") raises a desktop notification, unless the window is active on that conversation. Turn this off under **Settings → General → Notifications → Cloud conversations** (on by default). Linux uses `notify-send` (clicking opens the conversation with libnotify 0.8 or newer), macOS uses `osascript` (no click action); Windows does not show notifications yet.
- The sidebar shows the running cost per conversation; each reply shows its input and output tokens and cost. Pricing uses the per-million-token rates on the model, which the OpenRouter catalogue fills in for you.
- Chatty only ever appends to the prompt it sends — the system instructions, tool list and prior turns already sent are never rewritten — so a provider's prompt cache keeps recognising them turn after turn. Providers that price cached input lower pass that saving straight through to the cost shown here.
- **Regenerate** under a reply asks for a fresh answer. Chatty keeps both versions, which is what makes preference-pair export possible ([Advanced](./advanced.md)).

![Token and cost tracking](../assets/animations/advanced_token_tracking.gif)

## Sending a conversation to the cloud

With a Hive account, **Send to the cloud…** keeps a conversation running after you close the laptop, and **Continue on this device…** brings it back. The dialog says what goes with it and what stays on this computer before anything leaves. While a conversation runs in the cloud, a globe icon marks it in the sidebar and the composer's model chip shows the cloud model. See [Use chatty with your Hive account](./hive-account.md).

## Themes and text

Settings → **General** offers twenty-odd theme families (Ayu, Catppuccin, Everforest, Flexoki, Gruvbox, Matrix, Solarized, Tokyo Night and more), a **Dark Mode** switch for the light or dark variant of each, and a **Font Size** from 8 to 32.

## Next

- [Agents & tools](./agents-and-tools.md)
- [Providers & models](./providers-and-models.md)
- [Advanced](./advanced.md)
