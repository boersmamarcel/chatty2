#!/usr/bin/env bash
# Fails when `reqwest::Client::builder` or `reqwest::Client::new` appears under
# crates/chatty-core/src, crates/chatty-browser/src or crates/chatty-tools-docs/src
# outside a file listed in
# scripts/check-http-client-allow.txt (one `path | reason` per line).
# Test code is allow-listed by file, like any other. Tools reach the network
# through chatty_guard::http_client, which carries the SSRF guard; a bare
# client skips it.
set -uo pipefail
cd "$(dirname "$0")/.."

allow=scripts/check-http-client-allow.txt
fail=0
files=$(grep -rlE 'reqwest::Client::(builder|new)' \
  crates/chatty-core/src crates/chatty-browser/src crates/chatty-tools-docs/src 2>/dev/null || true)
for file in $files; do
  if ! grep -qE "^${file//./\\.} \| ." "$allow"; then
    echo "BARE HTTP CLIENT in $file:"
    grep -nE 'reqwest::Client::(builder|new)' "$file"
    fail=1
  fi
done

if [ "$fail" -ne 0 ]; then
  echo "  Build clients through chatty_guard::http_client, or add the file to $allow with a reason."
else
  echo "http-client check: OK"
fi
exit "$fail"
