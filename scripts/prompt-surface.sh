#!/usr/bin/env bash
# Move check C3: the tools the model sees are byte-identical before and after.
#
# `prompt-surface.lock` holds one sha256 per feature set of chatty-core: the
# hash of the serialized tool definitions (names, descriptions, parameter
# schemas, order) an agent with every tool switched on sends to the provider.
# The test `prompt_surface_matches_lock` compares the build it runs in with the
# lock, so `cargo test` already checks the default set. This script does the
# same for the other sets, and rewrites the lock after a deliberate change.
#
# Usage:
#   scripts/prompt-surface.sh --check [set…]    compare (default: the `default` set)
#   scripts/prompt-surface.sh --check --all     compare every set
#   scripts/prompt-surface.sh --update [set…|--all]   rewrite the lock lines
#   scripts/prompt-surface.sh --dump <set>      print the block itself
#   scripts/prompt-surface.sh --tools <set>     one line per tool: name and a
#                                               short hash of its definition
#   scripts/prompt-surface.sh --list            show the sets
#
# Every set other than `default` is its own build of chatty-core's tests with
# different dependencies: minutes each, cold. Run `--all` on a move pull
# request and before a release; one set is enough while iterating.
#
# The lock holds Linux lines only: a tool description may name the platform.
set -euo pipefail
cd "$(dirname "$0")/.."

LOCK=prompt-surface.lock
TEST=factories::agent_factory::tool_block_determinism::prompt_surface_matches_lock

# name|cargo feature flags. `server*` are what hive's chatty-server builds.
SETS=(
  "default|"
  "mcp|--no-default-features --features mcp"
  "server|--no-default-features --features mcp,math-render,duckdb"
  "server-docs|--no-default-features --features mcp,math-render,duckdb,excel,docx,pptx,pdf,archive"
  "server-browser|--no-default-features --features mcp,math-render,duckdb,browser"
)

flags_for() {
  local entry
  for entry in "${SETS[@]}"; do
    if [ "${entry%%|*}" = "$1" ]; then
      echo "${entry#*|}"
      return 0
    fi
  done
  echo "unknown set: $1 (see --list)" >&2
  return 1
}

MODE=""
ALL=0
CHOSEN=()
while [ $# -gt 0 ]; do
  case "$1" in
    --check|--update|--dump|--tools|--list) MODE="${1#--}"; shift ;;
    --all) ALL=1; shift ;;
    -h|--help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) CHOSEN+=("$1"); shift ;;
  esac
done
[ -n "$MODE" ] || { sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

if [ "$MODE" = list ]; then
  for entry in "${SETS[@]}"; do
    printf '%-16s %s\n' "${entry%%|*}" "${entry#*|}"
  done
  exit 0
fi

if [ "$ALL" -eq 1 ]; then
  CHOSEN=()
  for entry in "${SETS[@]}"; do CHOSEN+=("${entry%%|*}"); done
elif [ "${#CHOSEN[@]}" -eq 0 ]; then
  CHOSEN=(default)
fi

# Prints "<key> <sha>" for one set; with $2 = dump, the block on stdout too.
surface_of() {
  local flags out
  flags=$(flags_for "$1")
  # shellcheck disable=SC2086  # $flags is a list of words on purpose
  out=$(CHATTY_PROMPT_SURFACE_PRINT=1 ${2:+CHATTY_PROMPT_SURFACE_DUMP=1} \
    cargo test -p chatty-core $flags --lib -- --exact "$TEST" --nocapture 2>&1) || {
    echo "$out" | tail -40 >&2
    echo "the build or the test failed for set \`$1\`" >&2
    return 1
  }
  if [ -n "${2:-}" ]; then
    echo "$out" | sed -n '/^CHATTY_TOOL_BLOCK_BEGIN$/,/^CHATTY_TOOL_BLOCK_END$/p' | sed '1d;$d'
    return 0
  fi
  echo "$out" | sed -n 's/^PROMPT_SURFACE //p' | tail -1
}

if [ "$MODE" = tools ]; then
  [ "${#CHOSEN[@]}" -eq 1 ] || { echo "--tools takes one set" >&2; exit 2; }
  flags=$(flags_for "${CHOSEN[0]}")
  # shellcheck disable=SC2086
  CHATTY_PROMPT_SURFACE_PRINT=1 cargo test -p chatty-core $flags --lib -- \
    --exact "$TEST" --nocapture 2>/dev/null | grep -E '^  [a-z_]+ [0-9a-f]{12}$'
  exit 0
fi

if [ "$MODE" = dump ]; then
  [ "${#CHOSEN[@]}" -eq 1 ] || { echo "--dump takes one set" >&2; exit 2; }
  surface_of "${CHOSEN[0]}" dump
  exit 0
fi

fail=0
for name in "${CHOSEN[@]}"; do
  line=$(surface_of "$name")
  [ -n "$line" ] || { echo "$name: the test printed no hash" >&2; exit 1; }
  key=${line%% *}
  sha=${line##* }
  locked=$(grep -F -- "$key " "$LOCK" 2>/dev/null | grep -v '^#' | awk -v k="$key" '$1 == k {print $2}' || true)
  if [ "$MODE" = update ]; then
    if [ "$sha" = "$locked" ]; then
      echo "$name: unchanged"
    else
      tmp=$(mktemp)
      awk -v k="$key" '$1 != k' "$LOCK" >"$tmp"
      echo "$key $sha" >>"$tmp"
      # Header comments first, then the lines sorted, so a diff is one line.
      { grep '^#' "$tmp" || true; grep -v '^#' "$tmp" | grep -v '^$' | sort; } >"$LOCK"
      rm -f "$tmp"
      echo "$name: ${locked:-<none>} -> $sha"
    fi
  elif [ -z "$locked" ]; then
    echo "$name: no line for \`$key\` in $LOCK (run --update $name)"
    fail=1
  elif [ "$sha" = "$locked" ]; then
    echo "$name: OK"
  else
    echo "$name: CHANGED"
    echo "  locked $locked"
    echo "  built  $sha"
    fail=1
  fi
done

if [ "$fail" -ne 0 ]; then
  echo "prompt-surface check: FAILED. A move pull request must not change what"
  echo "the model sees; after a deliberate change run --update and commit the lock."
  exit 1
fi
[ "$MODE" = update ] || echo "prompt-surface check: OK"
