#!/usr/bin/env bash
# Run the live browser tests (a real Chrome) from whichever crate holds them.
#
# The tests are `#[ignore]`d and live in a `tests/browser_live.rs`. Finding
# the crate here, instead of naming it in ci.yml, means the browser code can
# move to its own crate without a workflow edit.
#
#   CHATTY_CHROME=/path/to/chrome scripts/ci-browser-live.sh
set -euo pipefail
cd "$(dirname "$0")/.."

file="$(git ls-files 'crates/*/tests/browser_live.rs' | head -1)"
[ -n "$file" ] || { echo "no crates/*/tests/browser_live.rs in this tree" >&2; exit 1; }
package="$(basename "$(dirname "$(dirname "$file")")")"
echo "live browser tests are in $package"
cargo test -p "$package" --all-features --test browser_live -- --ignored --test-threads=1
