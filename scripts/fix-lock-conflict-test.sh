#!/usr/bin/env bash
# Behavioral tests for scripts/fix-lock-conflict.sh, on throwaway repositories (no network).
# Run by scripts/ci-checks.sh; safe to run directly.
set -uo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fix-lock-conflict.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail=0

check() { # check <name> <command...>
  local name="$1"
  shift
  if "$@"; then echo "ok   $name"; else echo "FAIL $name"; fail=1; fi
}

# A workspace of crates, each at the workspace version, with a lock, on a branch `main`.
new_repo() { # new_repo <dir>
  local dir="$1"
  mkdir -p "$dir" && cd "$dir" || exit 1
  git init -q -b main . && git config user.email t@example.invalid && git config user.name t
  printf '[workspace]\nmembers = ["crates/*"]\nresolver = "3"\n\n[workspace.package]\nversion = "0.9.35"\nedition = "2024"\n' >Cargo.toml
  add_crate a
  cargo generate-lockfile --offline -q
  git add -A && git commit -q -m base
}

add_crate() { # add_crate <name> [dependency]
  local dep=""
  [ -z "${2:-}" ] || dep="$2 = { path = \"../$2\" }"
  mkdir -p "crates/$1/src"
  printf '[package]\nname = "%s"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\n%s\n' \
    "$1" "$dep" >"crates/$1/Cargo.toml"
  echo "pub fn f() {}" >"crates/$1/src/lib.rs"
}

bump() { # the release's "Bump version" commit: workspace version and lock together
  sed -i 's/^version = "0.9.35"$/version = "0.9.36"/' Cargo.toml
  sed -i 's/^version = "0.9.35"$/version = "0.9.36"/' Cargo.lock
  git commit -qam bump
}

# 1. The branch adds a crate while main bumps the version: only Cargo.lock conflicts.
new_repo "$work/one"
git checkout -q -b branch
add_crate b
cargo generate-lockfile --offline -q
git add -A && git commit -q -m "add b"
git checkout -q main && bump && git checkout -q branch
before_b="$(grep -c 'name = "b"' Cargo.lock)"
"$SCRIPT" main >"$work/one.out" 2>&1
code=$?
check "lock-only conflict is fixed (exit 0)" test "$code" -eq 0
check "no merge left open" test ! -e .git/MERGE_HEAD
check "the new crate keeps its lock entry" test "$(grep -c 'name = "b"' Cargo.lock)" -eq "$before_b"
check "every first-party version moved to the bump" test "$(grep -c 'version = "0.9.35"' Cargo.lock)" -eq 0
check "the lock is valid" cargo metadata --locked --offline --format-version 1 >/dev/null 2>&1
check "the merge is committed" git merge-base --is-ancestor main HEAD
check "a second run finds nothing to do" "$SCRIPT" main >/dev/null 2>&1

# 2. A second file conflicts too: stop, undo, say why.
new_repo "$work/two"
git checkout -q -b branch
add_crate b
echo "pub fn g() { /* branch */ }" >crates/a/src/lib.rs
cargo generate-lockfile --offline -q
git add -A && git commit -q -m "branch"
git checkout -q main
echo "pub fn g() { /* main */ }" >crates/a/src/lib.rs
git commit -qam "main edits a" && bump && git checkout -q branch
head_before="$(git rev-parse HEAD)"
"$SCRIPT" main >"$work/two.out" 2>&1
code=$?
check "another conflicting file stops (exit 2)" test "$code" -eq 2
check "the reason names the file" grep -q 'NOT DONE: conflicts in more than Cargo.lock: .*crates/a/src/lib.rs' "$work/two.out"
check "the merge is undone" test ! -e .git/MERGE_HEAD
check "the branch is where it was" test "$(git rev-parse HEAD)" = "$head_before"

# 3. Main changed a dependency edge too: the branch's lock cannot be right, stop.
new_repo "$work/three"
git checkout -q -b branch
add_crate b
cargo generate-lockfile --offline -q
git add -A && git commit -q -m "add b"
git checkout -q main
add_crate c && add_crate a c
cargo generate-lockfile --offline -q
git add -A && git commit -q -m "main: a depends on c" && bump && git checkout -q branch
"$SCRIPT" main >"$work/three.out" 2>&1
code=$?
check "a lock that main also changed stops (exit 2)" test "$code" -eq 2
check "the reason says the lock is not valid" grep -q 'NOT DONE: Cargo.lock is still not valid' "$work/three.out"
check "the merge is undone" test ! -e .git/MERGE_HEAD

# 4. A base that is not here, and a dirty tree.
new_repo "$work/four"
"$SCRIPT" origin/main >"$work/four.out" 2>&1
check "an unknown base stops (exit 2)" test "$?" -eq 2
check "the reason names the base" grep -q "NOT DONE: the base 'origin/main' is not in this checkout" "$work/four.out"
git checkout -q -b branch && echo x >>crates/a/src/lib.rs
"$SCRIPT" main >"$work/dirty.out" 2>&1
check "uncommitted changes stop (exit 2)" test "$?" -eq 2

exit "$fail"
