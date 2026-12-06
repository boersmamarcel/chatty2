#!/usr/bin/env bash
# Is moving these files from one crate to another a pure move? (AGE-2642)
#
# Run it BEFORE a move issue is filed, and paste its last line into the issue:
#   measured: pure move
#   measured: needs <list>      (exit 1: do not file the issue until the list is decided)
#
# It reads the files that would move and lists what they import that the target crate would
# lack:
#   * `crate::<module>` paths whose module does not move with them (they stay in the source);
#   * `<source_crate>::` paths (e.g. `chatty_core::`), which the target cannot name when it
#     does not depend on the source (the usual case: the source re-exports the moved module);
#   * third-party crates the source crate depends on and the target does not.
# It reads source text, not the compiler's resolution: a `use` through a re-export or a macro
# can be missed, and a name in a comment or string can be counted. A "pure move" here is the
# check's answer, and the move's own `cargo check -p <target>` is the proof.
#
# Usage: scripts/check-move-deps.sh <source-crate-dir> <target-crate-dir> <file-or-dir>...
#   e.g. scripts/check-move-deps.sh crates/chatty-core crates/chatty-tools-docs \
#          crates/chatty-core/src/tools/chart_tool.rs
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

if [ $# -lt 3 ]; then
  sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi

python3 - "$@" <<'PY'
import re, sys, tomllib
from pathlib import Path

src, dst, *moving = sys.argv[1:]
src, dst = Path(src), Path(dst)


def deps(crate: Path) -> dict:
    """Dependency name -> import name (a dependency's `package` rename is its key, `-` is `_`)."""
    manifest = tomllib.loads((crate / "Cargo.toml").read_text())
    names = {}
    for table in ("dependencies", "dev-dependencies"):
        for name in manifest.get(table, {}):
            names[name.replace("-", "_")] = name
    return names, manifest["package"]["name"].replace("-", "_")


src_deps, src_name = deps(src)
dst_deps, dst_name = deps(dst)

files = []
for entry in moving:
    path = Path(entry)
    if path.is_dir():
        files += sorted(path.rglob("*.rs"))
    elif path.is_file():
        files.append(path)
    else:
        sys.exit(f"no such file or directory: {entry}")

src_root = src / "src"
moved = set()
for f in files:
    rel = f.relative_to(src_root) if f.is_relative_to(src_root) else None
    if rel is not None:
        # A file's module path, e.g. tools/chart_tool.rs -> tools::chart_tool, tools/x/mod.rs -> tools::x
        parts = list(rel.with_suffix("").parts)
        if parts and parts[-1] == "mod":
            parts.pop()
        moved.add("::".join(parts))


def stays(path: str) -> bool:
    """`crate::a::b::C`: true when module a::b is not part of what moves."""
    segs = path.split("::")
    return not any("::".join(segs[:n]) in moved for n in range(1, len(segs) + 1))


strip = re.compile(r"//[^\n]*|/\*.*?\*/", re.S)
needs = {}
for f in files:
    text = strip.sub("", f.read_text())
    # Test modules compile with the file, but a test-only import is the move's own business.
    for path in re.findall(r"\bcrate::((?:\w+::)*\w+)", text):
        if stays(path):
            needs.setdefault("crate::" + "::".join(path.split("::")[:2]), set()).add(f.name)
    for m in re.findall(rf"\b{src_name}::((?:\w+::)*\w+)", text):
        needs.setdefault(f"{src_name}::" + "::".join(m.split("::")[:2]), set()).add(f.name)
    for ident in set(re.findall(r"\b([a-z][a-z0-9_]*)::", text)):
        if ident in src_deps and ident not in dst_deps and ident != dst_name:
            needs.setdefault(f"dependency {src_deps[ident]}", set()).add(f.name)

print(f"{len(files)} file(s), {sum(f.read_text().count(chr(10)) for f in files)} lines: {src} -> {dst}")
for need in sorted(needs):
    print(f"  needs {need}   (in {', '.join(sorted(needs[need]))})")
if needs:
    print("measured: needs " + ", ".join(sorted(needs)))
    sys.exit(1)
print("measured: pure move")
PY
