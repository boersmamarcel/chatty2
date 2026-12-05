# Desktop smoke test

Starts the **real desktop app**, runs scripted turns in it, and checks what it
did. No model, no API key, no network.

```bash
cargo build -p chatty-gpui -p chatty-tui
scripts/desktop-smoke.sh              # every scenario, about two minutes
scripts/desktop-smoke.sh pdf excel    # some of them
```

Needs `xvfb openbox xdotool ffmpeg imagemagick x11-apps mesa-vulkan-drivers
python3`, and for the `browser` scenario a Chrome (`CHATTY_CHROME`, or an
installed `google-chrome` / `chromium`).

## How it works

It reuses the animation recorder's driver (`scripts/animations/record.sh`,
see its README): the app runs in a virtual X display with software rendering
and a throw-away `HOME`, against `mock_ollama.py`, a scripted stand-in for
Ollama, and is driven with `xdotool`. Nothing is recorded.

After a scenario's steps, `check.py` judges the run from **what it left
behind**, never from pixels:

| Check | Evidence |
| -- | -- |
| the app survived | the process was still running when the steps ended, and its log has no panic |
| the turn finished | the scripted model's log counts its finished text replies |
| the tools are in the binary | the tool names in the first chat request the app sent |
| a tool really ran | the text of the tool results the app sent back to the model |
| the answer was saved | the string is in the conversation store of the throw-away profile |
| files were written | they exist in the workspace, with the expected content |

The last frame of every scenario is kept as
`target/desktop-smoke/<scenario>/final.png` for a person to glance at.

## Scenarios

| Scenario | What it proves |
| -- | -- |
| `answer` | the app starts, takes a message, streams an answer and saves it |
| `approval` | a shell command waits for the user's OK, runs only after Alt+Y, and not before |
| `excel` | the spreadsheet tools write a workbook and read it back |
| `pdf` | Typst writes a PDF and the PDF tools read its text back |
| `render` | a chart is drawn and saved; an answer with a Mermaid diagram and a formula renders without a crash |
| `delegate` | the leader hands a task to a local worker (a `chatty-tui` the app starts) and gets its answer |
| `browser` | the built-in browser opens a page of the workspace and reads it |
| `settings` | the Settings window opens (Ctrl+,) and the app still answers afterwards |

Steps use the keyboard wherever the app has a shortcut: pointer coordinates
break when the layout changes. The one pointer click left is the recorder's
`say`, which clicks the composer before it types.

## Adding a scenario

A scenario is `scenarios/<name>/` with the recorder's files (`scenario.json`,
`steps.sh`, optional `settings.sh`, `workspace/`, `profile/`, `setup.sh`) plus
`expect.json`; `check.py --help` lists its keys. Give every scripted answer a
marker no other text contains (`SMOKE-DONE-…`), so "saved" means this answer.

A new scenario has to pass ten runs in a row on unchanged `main` before it
gates anything. One that fails without a code change is fixed or removed:
a smoke test people learn to re-run protects nothing.

## What it does not cover

How the app looks, pointer-level interaction, and macOS and Windows (the
driver is X11). `chatty --self-check` covers those two systems at the level
of "every tool is in the binary and its libraries load"; the release builds
run it.
