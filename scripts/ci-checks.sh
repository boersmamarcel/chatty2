#!/usr/bin/env bash
# The repository checks CI runs that need no build: one line per check.
#
# `.github/**` is a gate path: a pull request that edits a workflow is never
# merged unattended. A new check therefore goes HERE, in a script the `test`
# job already calls, and not into ci.yml. Each check is a script that exits
# non-zero with a message that says what to do.
#
#   scripts/ci-checks.sh
set -uo pipefail
cd "$(dirname "$0")/.."

status=0
run() {
  echo "== $*"
  "$@" || status=1
}

run bash scripts/check-no-core-reexports.sh
run bash scripts/check-http-client.sh
run bash scripts/fix-lock-conflict-test.sh
run bash scripts/check-move-deps-test.sh
run bash scripts/check-layering.sh
run bash scripts/check-spawn.sh

exit "$status"
