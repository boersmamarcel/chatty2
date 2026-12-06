#!/usr/bin/env bash
# Fails when a data module reaches up into behaviour. Files under
# crates/chatty-core/src/models/ and crates/chatty-core/src/settings/ must not
# mention crate::services, crate::tools, crate::factories or crate::session,
# unless the file is listed in scripts/check-layering.allow
# (one `path-or-glob: reason` per line; `#` starts a comment).
# `#[cfg(test)] mod` sections and files named *test* are not scanned.
# Each offending line is printed as file:line:text.
#
#   scripts/check-layering.sh
set -uo pipefail
cd "$(dirname "$0")/.."

allow=scripts/check-layering.allow
roots="crates/chatty-core/src/models crates/chatty-core/src/settings"
pattern='crate::(services|tools|factories|session)'

# Print file:line:text for every match outside #[cfg(test)] mod blocks.
scan() {
  awk -v pat="$pattern" '
    function braces(s,   o, c, t) {
      t = s; o = gsub(/\{/, "", t); t = s; c = gsub(/\}/, "", t); return o - c
    }
    FNR == 1 { skip = 0; depth = 0; pending = 0 }
    {
      if (skip) {
        depth += braces($0)
        if (depth <= 0 && $0 ~ /\}/) skip = 0
        next
      }
      if ($0 ~ /^[ \t]*#\[cfg\(test\)\]/) { pending = 1; next }
      if (pending) {
        if ($0 ~ /^[ \t]*(pub(\([a-z]+\))? )?mod [A-Za-z0-9_]+[ \t]*\{/) {
          skip = 1; depth = braces($0); pending = 0
          if (depth <= 0) skip = 0
          next
        }
        if ($0 !~ /^[ \t]*#\[/) pending = 0
      }
      if ($0 ~ pat) print FILENAME ":" FNR ":" $0
    }' "$@"
}

allowed() { # $1 = file
  [ -f "$allow" ] || return 1
  local key
  while IFS= read -r line; do
    case "$line" in ''|'#'*) continue ;; esac
    key=${line%%:*}
    # shellcheck disable=SC2254
    case "$1" in $key) return 0 ;; esac
  done < "$allow"
  return 1
}

# Every allow-list line needs a reason.
bad=$(grep -vE '^[[:space:]]*(#|$)' "$allow" 2>/dev/null | grep -vE '^[^:]+: .+' || true)
if [ -n "$bad" ]; then
  echo "LAYERING allow-list line without a reason in $allow:"
  echo "$bad"
  exit 1
fi

fail=0
files=$(find $roots -name '*.rs' ! -iname '*test*' | sort)
# shellcheck disable=SC2086
hits=$(scan $files)
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  file=${hit%%:*}
  if ! allowed "$file"; then
    echo "$hit"
    fail=1
  fi
done <<< "$hits"

if [ "$fail" -ne 0 ]; then
  echo "  models/ and settings/ are data: move the type down, the function up, or invert with a trait."
  echo "  A reference that cannot go without changing a stored or wire format goes in $allow, with a reason."
else
  echo "layering check: OK"
fi
exit "$fail"
