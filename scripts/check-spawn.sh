#!/usr/bin/env bash
# Every process the agent's host starts goes through chatty_guard::process
# (AGE-2580). Fails on `Command::new` under chatty-core, chatty-browser and
# chatty-secrets sources outside test code, unless the file is in
# scripts/spawn-allowlist.txt (path|reason). Test code is: tests.rs, *_tests.rs,
# files under tests/, and everything from a column-0 `#[cfg(...test...)]` that
# is directly followed by `mod name {` to the end of the file.
#
#   scripts/check-spawn.sh
set -uo pipefail
cd "$(dirname "$0")/.."

allow=scripts/spawn-allowlist.txt
dirs=(crates/chatty-core/src crates/chatty-browser/src crates/chatty-secrets/src)
status=0

while IFS= read -r line; do
  [ -z "$line" ] && continue
  case "$line" in \#*) continue ;; esac
  case "$line" in
    *'|'?*) ;;
    *) echo "check-spawn: $allow: entry without a reason: $line" >&2; status=1 ;;
  esac
done < "$allow"

files=$(find "${dirs[@]}" -name '*.rs' 2>/dev/null | sort)
while IFS= read -r file; do
  case "$file" in
    */tests.rs|*_tests.rs|*/tests/*) continue ;;
  esac
  if grep -q "^${file}|" "$allow"; then continue; fi
  awk -v f="$file" '
    function trimmed(s) { sub(/^[ \t]+/, "", s); return s }
    {
      if (pending) {
        pending = 0
        if ($0 ~ /^(pub(\([a-z]+\))? )?mod [A-Za-z0-9_]+ *\{/) intest = 1
      }
      if ($0 ~ /^#\[cfg\(.*test.*\)\]/) pending = 1
      if (intest) next
      t = trimmed($0)
      if (t ~ /^\/\//) next
      if ($0 ~ /Command::new/) {
        printf "%s:%d: %s\n", f, NR, t
        bad = 1
      }
    }
    END { exit bad }
  ' "$file" >> /tmp/check-spawn.$$ || status=1
done <<< "$files"

if [ -s /tmp/check-spawn.$$ ]; then
  echo "check-spawn: Command::new outside chatty_guard::process:" >&2
  cat /tmp/check-spawn.$$ >&2
  echo "Use chatty_guard::process::command / async_command, or add the file to $allow with a reason." >&2
  status=1
fi
rm -f /tmp/check-spawn.$$
[ "$status" -eq 0 ] && echo "check-spawn: ok"
exit "$status"
