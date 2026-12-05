#!/usr/bin/env python3
"""Judge one desktop smoke run from what it left behind. No pixels are compared.

  check.py --run-dir target/desktop-smoke/<scenario> --expect scenarios/<scenario>/expect.json

`record.sh` leaves, per scenario: the app's log and whether it was still
running at the end, the scripted model's log and every chat request the app
sent it, the throw-away profile (settings and the conversation store) and the
workspace. `expect.json` says what must be true of them; every key is optional:

  "turns"          the scripted model finished at least this many text replies
  "tools_offered"  tool names the app's first chat request must offer
  "tools_absent"   tool names it must not offer
  "tool_results"   patterns: each must match the text of some tool result the
                   app sent back to the model (the tool really ran and
                   returned this)
  "stored"         strings: each must be in the conversation store on disk
                   (the answer was saved, not only painted)
  "files"          [{"path": glob under the workspace, "contains": [patterns]}]
  "absent"         globs under the workspace that must match nothing

Always checked: the app was still running when the steps ended, and its log
has no panic.

Exit 0 when everything holds, 1 otherwise; one line per check either way.
"""

import argparse
import glob
import json
import re
import sys
from pathlib import Path


def chat_requests(run: Path) -> list[dict]:
    out = []
    for p in sorted((run / "requests").glob("chat-*.json")):
        try:
            out.append(json.loads(p.read_text()))
        except ValueError:
            pass
    return out


def text_of(content) -> str:
    if isinstance(content, list):
        return " ".join(str(p.get("text", "")) if isinstance(p, dict) else str(p) for p in content)
    return "" if content is None else str(content)


def store_bytes(run: Path) -> bytes:
    """Everything the app saved under its data and config dirs. The store is
    SQLite with plain UTF-8 text, so a byte search finds a saved message
    without this script knowing the schema."""
    blob = b""
    for root in (run / "home" / ".local" / "share", run / "home" / ".config"):
        for p in sorted(root.rglob("*")):
            if p.is_file() and p.stat().st_size < 50_000_000:
                blob += p.read_bytes()
    return blob


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run-dir", type=Path, required=True)
    ap.add_argument("--expect", type=Path, required=True)
    a = ap.parse_args(argv)
    run, want = a.run_dir, json.loads(a.expect.read_text())
    results: list[tuple[bool, str]] = []

    def check(ok: bool, what: str) -> None:
        results.append((bool(ok), what))

    alive = (run / "app.alive").read_text().strip() if (run / "app.alive").exists() else "unknown"
    check(alive == "yes", f"the app was still running at the end ({alive})")
    log = (run / "app.log").read_text(errors="replace") if (run / "app.log").exists() else ""
    panic = next((line for line in log.splitlines() if "panicked at" in line), None)
    check(panic is None, "no panic in the app log" + (f": {panic[:160]}" if panic else ""))

    mock = (run / "mock.log").read_text(errors="replace") if (run / "mock.log").exists() else ""
    if "turns" in want:
        done = mock.count("turn complete")
        check(done >= want["turns"], f"the model finished {done} text replies (need {want['turns']})")

    requests = [r for r in chat_requests(run) if r.get("tools")]
    offered = sorted(
        {t.get("function", {}).get("name", "") for t in (requests[0]["tools"] if requests else [])}
    )
    for name in want.get("tools_offered", []):
        check(name in offered, f"tool offered: {name}")
    for name in want.get("tools_absent", []):
        check(name not in offered, f"tool not offered: {name}")

    results_text = [
        text_of(m.get("content"))
        for r in chat_requests(run)
        for m in r.get("messages", [])
        if m.get("role") == "tool"
    ]
    for pattern in want.get("tool_results", []):
        hit = any(re.search(pattern, t, re.IGNORECASE | re.DOTALL) for t in results_text)
        check(hit, f"a tool result matches /{pattern}/")

    if want.get("stored"):
        blob = store_bytes(run)
        for needle in want["stored"]:
            check(needle.encode() in blob, f"saved in the profile: {needle!r}")

    ws = run / "workspace"
    for spec in want.get("files", []):
        hits = sorted(glob.glob(str(ws / spec["path"]), recursive=True))
        if not hits:
            check(False, f"file exists: {spec['path']}")
            continue
        check(True, f"file exists: {spec['path']}")
        body = Path(hits[0]).read_bytes().decode("utf-8", "replace")
        for pattern in spec.get("contains", []):
            check(re.search(pattern, body) is not None, f"{spec['path']} matches /{pattern}/")
    for pattern in want.get("absent", []):
        check(not glob.glob(str(ws / pattern), recursive=True), f"no file matches {pattern}")

    for ok, what in results:
        print(("  ok    " if ok else "  FAIL  ") + what)
    return 0 if all(ok for ok, _ in results) else 1


if __name__ == "__main__":
    sys.exit(main())
