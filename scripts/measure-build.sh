#!/usr/bin/env bash
# Move check C12: what a build of chatty-core costs, as one table row.
#
# Run by hand before and after a phase of the crate-boundaries work, never in
# CI: it builds in a scratch directory from cold, which takes several minutes
# and a few GB. It appends a row to docs/research/crate-boundaries-measurements.md.
#
# Usage: scripts/measure-build.sh [--jobs N] [--label TEXT] [--no-append]
#
# What it measures, on the commit that is checked out:
#   cold check     cargo check -p chatty-core, empty build directory
#   re-check       the same after appending a comment to one file in services/
#                  and one in tools/ (the files are restored afterwards)
#   test build     cargo test -p chatty-core --lib --no-run: wall time, peak
#                  resident memory of the heaviest process, test binary size
#   lines          lines of Rust under crates/chatty-core/src
set -euo pipefail
export LC_ALL=C  # a comma as the decimal sign would break the table
cd "$(dirname "$0")/.."

JOBS=12
LABEL=""
APPEND=1
while [ $# -gt 0 ]; do
  case "$1" in
    --jobs) JOBS="$2"; shift 2 ;;
    --label) LABEL="$2"; shift 2 ;;
    --no-append) APPEND=0; shift ;;
    -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

OUT=docs/research/crate-boundaries-measurements.md
SERVICES_FILE=crates/chatty-core/src/services/turn_budget.rs
TOOLS_FILE=crates/chatty-core/src/tools/calculate_tool.rs
for f in "$SERVICES_FILE" "$TOOLS_FILE"; do
  [ -f "$f" ] || { echo "missing $f: pick another file to touch" >&2; exit 1; }
done
if ! git diff --quiet -- "$SERVICES_FILE" "$TOOLS_FILE"; then
  echo "the files this script touches have local changes; commit or stash first" >&2
  exit 1
fi

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/chatty-measure-XXXXXX")"
restore() {
  git checkout -q -- "$SERVICES_FILE" "$TOOLS_FILE" 2>/dev/null || true
  rm -rf "$SCRATCH"
}
trap restore EXIT

export CARGO_BUILD_JOBS="$JOBS"
export CARGO_BUILD_BUILD_DIR="$SCRATCH/build"
export CARGO_TARGET_DIR="$SCRATCH/target"

# Seconds a command takes; its output goes to a log kept until exit.
timed() {
  local start end
  start=$(date +%s)
  "$@" >"$SCRATCH/last.log" 2>&1 || { tail -30 "$SCRATCH/last.log" >&2; exit 1; }
  end=$(date +%s)
  echo $((end - start))
}

echo "cold check..." >&2
cold=$(timed cargo check -p chatty-core --locked)

echo "// measure-build touch" >>"$SERVICES_FILE"
recheck_services=$(timed cargo check -p chatty-core --locked)
echo "// measure-build touch" >>"$TOOLS_FILE"
recheck_tools=$(timed cargo check -p chatty-core --locked)
git checkout -q -- "$SERVICES_FILE" "$TOOLS_FILE"

echo "test build..." >&2
start=$(date +%s)
/usr/bin/time -v cargo test -p chatty-core --lib --no-run --locked \
  >"$SCRATCH/test.log" 2>&1 || { tail -30 "$SCRATCH/test.log" >&2; exit 1; }
test_build=$(( $(date +%s) - start ))
# `time -v` reports the largest single process of the tree: the linker or rustc.
peak_kb=$(awk -F': ' '/Maximum resident set size/ {print $2}' "$SCRATCH/test.log")
peak_gb=$(awk -v kb="$peak_kb" 'BEGIN { printf "%.1f", kb / 1048576 }')
test_bin=$(sed -n 's/.*Executable unittests src\/lib.rs (\(.*\))/\1/p' "$SCRATCH/test.log" | tail -1)
bin_mb=$(du -m "$test_bin" | cut -f1)

lines=$(find crates/chatty-core/src -name '*.rs' -print0 | xargs -0 cat | wc -l)
commit=$(git rev-parse --short HEAD)
today=$(date +%Y-%m-%d)

row="| $today | \`$commit\` | ${LABEL:-—} | $JOBS | $cold | $recheck_services | $recheck_tools | $test_build | $peak_gb | $bin_mb | $lines |"
echo "$row"
if [ "$APPEND" -eq 1 ]; then
  echo "$row" >>"$OUT"
  echo "appended to $OUT" >&2
fi
