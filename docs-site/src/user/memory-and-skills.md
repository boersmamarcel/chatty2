# Memory & skills

**When to read this:** You want the agent to remember things between conversations, or to reuse a procedure it has worked out once.

## Memory

Memory is on by default. The agent stores facts, preferences, decisions and project conventions as it works — you can also just tell it *remember that we deploy from the `release` branch* — and searches them when earlier context would help. Everything is kept in a local file on your machine ([where](./advanced.md)); nothing is uploaded.

Memory will not store secrets. If a note looks like an API key, token, private key or password, or contains one of the secrets you have saved in Chatty, the agent's `remember` call is refused and the agent is told why, so it can save the note without the secret. The refusal never repeats the secret itself.

Out of the box, recall is full-text search. **Semantic Search** adds search by meaning, so *how do we ship?* finds the note about the release branch; it needs an embedding provider.

### Settings → Memory

- **Enable Agent Memory** — the master switch.
- **Purge All Memory** — permanently delete every stored memory. This cannot be undone.
- **Enable Semantic Search**, with an **Embedding Provider** (it can differ from your chat model's provider) and an optional **Embedding Model** — leave it empty for the provider's default.
- **Memory Browser** — **Load Memories**, search them, **Refresh**, and **Delete** individual entries.

### Automatic recall and extraction

Two opt-in settings, both off by default, work on top of **Enable Agent Memory**. They have no switch in the desktop Settings page yet; turn them on with `chatty-tui --memory-auto-recall` and `--memory-auto-extract` for one run, or by setting `memory_auto_recall` / `memory_auto_extract` to `true` in the execution settings file.

- **Automatic recall** — on every message you send, Chatty searches memory with your text and puts up to 5 matches (at most 2,000 characters) in front of your message. The block is labelled as saved earlier, possibly out of date, and information rather than instructions. Entries marked tainted are never included. Saved notes are listed before exchanges saved by older versions, and the block ends by telling the agent to call `search_memory` if it does not answer the question. Delegated sub-agents do not recall.
- **Automatic extraction** — when a turn completes (not when it is stopped or fails), Chatty makes one extra tool-free model call that reads the conversation not yet read and lists up to 15 facts worth keeping (preferences, plans, decisions, dated events). Each fact (at most 300 characters) is stored like a `remember` call and tagged `extracted`. The secret check above applies; refused facts are skipped, and facts already stored are not duplicated. Each message is read once; a reopened conversation is read from its start on its first new turn. If the model's reply cannot be read, nothing is stored and the same messages are tried again next turn. Delegated sub-agents do not extract. This replaces the earlier *saved exchanges* option (`memory_save_exchanges`), which is gone; old settings files that still contain it load fine. With both on, recall can find extracted facts.

> [!NOTE]
> Memory is shared across conversations and across the desktop and terminal apps, so a fact the agent learns in one chat is available in the next.

## Skills

A skill is a named, reusable procedure — *deploy-to-staging*, *write-unit-tests* — that the agent can load and follow later. Ask it to save one (*save what you just did as a skill called deploy-to-staging*) and it writes the steps down under that name; on a later task it finds relevant skills through memory search and loads the instructions before starting.

You can also invoke a skill yourself: type `/` in the composer and pick it — skills appear in the picker with a skill badge.

A skill is a folder holding a `SKILL.md` file, in the [Agent Skills](https://agentskills.io) format that Claude Code, Codex, opencode and Cursor also read. The folder name is the skill name; the `description:` line in the file's frontmatter is what the picker shows:

```markdown
---
name: deploy-to-staging
description: Build, tag and push the current branch to staging.
---

1. Run the tests …
```

Chatty looks for skills in two places:

- **Project skills**, next to your code so they travel with the repository: `.agents/skills/<name>/SKILL.md` or `.claude/skills/<name>/SKILL.md`. Chatty searches the conversation's working folder and every folder above it up to the root of the git repository.
- **Global skills**, available in every project: `~/.agents/skills/<name>/SKILL.md` or `~/.claude/skills/<name>/SKILL.md` in your home folder. The path is the same on macOS, Linux and Windows (`%USERPROFILE%\.agents\skills\` on Windows).

Use `.agents/skills/` for new skills. Chatty reads `.claude/skills/` as well, so skills you already have for Claude Code show up without copying them. When two skills share a name, the project skill wins over the global one, and `.agents` wins over `.claude`.

The `/` picker rescans these folders each time you open it, so a skill you add while Chatty is running shows up the next time you type `/`.

## Next

- [Agents & tools](./agents-and-tools.md)
- [Sub-agents](./sub-agents.md)
- [Advanced](./advanced.md)
