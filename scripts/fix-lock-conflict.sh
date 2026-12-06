#!/usr/bin/env bash
# Bring a branch up to date with the base when only Cargo.lock conflicts (AGE-2644).
#
# After every merged move chatty2 cuts a release, and a "Bump version to X" pull request
# changes the workspace version in Cargo.toml and in every first-party entry of Cargo.lock.
# A branch that was open across the bump (it added a crate, or touched a dependency) then
# conflicts on Cargo.lock. This does what a person did by hand, on the branch itself:
#
#   1. merge the base into the branch;
#   2. if nothing but Cargo.lock conflicts: keep the branch's Cargo.lock and change only the
#      version of its first-party packages (no `source`) from the branch's workspace version to
#      the merged one;
#   3. check it with `cargo metadata --locked --offline`, then commit the merge.
#
# Anything else is not this script's to fix: the merge is undone and it exits 2 with a reason
# a worker can use as its NOT DONE note. The worker then pushes the branch normally.
#
# Usage: scripts/fix-lock-conflict.sh [base-ref]     (default: origin/main)
# Exit:  0 up to date, merged cleanly or fixed   2 stopped: say why, change nothing
set -uo pipefail
cd "$(git rev-parse --show-toplevel)" || exit 2

base="${1:-origin/main}"

stop() {
  git merge --abort 2>/dev/null || true
  echo "NOT DONE: $*" >&2
  exit 2
}

git rev-parse --verify --quiet "$base^{commit}" >/dev/null ||
  stop "the base '$base' is not in this checkout (no route to GitHub?); fetch it, or a person merges it"
[ -z "$(git status --porcelain --untracked-files=no)" ] ||
  stop "the working tree has uncommitted changes; commit them before bringing in $base"
git merge-base --is-ancestor "$base" HEAD && {
  echo "already contains $base"
  exit 0
}

old="$(git show HEAD:Cargo.toml | sed -n '/^\[workspace\.package\]/,/^\[/p' | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -1)"

if git merge --no-edit "$base" >/dev/null 2>&1; then
  echo "merged $base without conflicts"
  exit 0
fi

conflicted="$(git diff --name-only --diff-filter=U)"
[ "$conflicted" = "Cargo.lock" ] ||
  stop "conflicts in more than Cargo.lock: $(echo "$conflicted" | tr '\n' ' ')"

new="$(sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -1)"
[ -n "$old" ] && [ -n "$new" ] || stop "could not read the workspace version of Cargo.toml before and after the merge"

git checkout --ours Cargo.lock || stop "could not take the branch's Cargo.lock"
if [ "$old" != "$new" ]; then
  python3 - "$old" "$new" <<'PY' || stop "could not rewrite the version lines of Cargo.lock"
import re, sys

old, new = sys.argv[1:3]
text = open("Cargo.lock").read()
out = []
for block in re.split(r"(?=^\[\[package\]\]$)", text, flags=re.M):
    # A first-party package has no `source`; only its version line moves.
    if block.startswith("[[package]]") and not re.search(r"^source = ", block, re.M):
        block = re.sub(
            r'^version = "%s"$' % re.escape(old), 'version = "%s"' % new, block, count=1, flags=re.M
        )
    out.append(block)
open("Cargo.lock", "w").write("".join(out))
PY
fi

if ! cargo metadata --locked --offline --format-version 1 >/dev/null 2>"${TMPDIR:-/tmp}/fix-lock-conflict.err"; then
  reason="$(tail -3 "${TMPDIR:-/tmp}/fix-lock-conflict.err" | tr '\n' ' ')"
  stop "Cargo.lock is still not valid after the version lines were updated (main changed dependencies too?): $reason"
fi

git add Cargo.lock
git commit --no-edit -q || stop "could not commit the merge"
echo "merged $base; Cargo.lock: first-party versions $old -> $new, checked with cargo metadata --locked --offline"
