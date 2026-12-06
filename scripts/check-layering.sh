#!/usr/bin/env bash
# Fails when a data module reaches up into behaviour. Files under
# crates/chatty-core/src/models/ and crates/chatty-core/src/settings/ must not
# mention crate::services, crate::tools, crate::factories or crate::session,
# unless scripts/check-layering.allow has an entry for that reference: one
# `<file> <substring>: <reason>` per line (`#` starts a comment). An offending
# line is allowed only if it is in that file and contains that substring. An
# entry that matches no offending line is stale and fails the check.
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

# Allow-list entries: parallel arrays of file, substring, and whether it matched.
efile=(); esub=(); eused=(); eline=()
if [ -f "$allow" ]; then
  # Every allow-list line needs a file, a substring and a reason.
  bad=$(grep -vE '^[[:space:]]*(#|$)' "$allow" | grep -vE '^[^[:space:]]+ .+: .+' || true)
  if [ -n "$bad" ]; then
    echo "LAYERING allow-list line not of the form '<file> <substring>: <reason>' in $allow:"
    echo "$bad"
    exit 1
  fi
  while IFS= read -r line; do
    case "$line" in ''|'#'*) continue ;; esac
    key=${line%%: *}
    efile+=("${key%% *}"); esub+=("${key#* }"); eused+=(0); eline+=("$line")
  done < "$allow"
fi

# allowed FILE TEXT: succeeds if an entry covers it, and marks that entry used.
allowed() {
  local i ok=1
  for i in "${!efile[@]}"; do
    if [ "${efile[$i]}" = "$1" ] && [[ "$2" == *"${esub[$i]}"* ]]; then
      eused[$i]=1; ok=0
    fi
  done
  return $ok
}

fail=0
files=$(find $roots -name '*.rs' ! -iname '*test*' | sort)
# shellcheck disable=SC2086
hits=$(scan $files)
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  file=${hit%%:*}
  rest=${hit#*:}
  text=${rest#*:}
  if ! allowed "$file" "$text"; then
    echo "$hit"
    fail=1
  fi
done <<< "$hits"

for i in "${!efile[@]}"; do
  if [ "${eused[$i]}" -eq 0 ]; then
    echo "STALE allow-list entry (matches nothing, remove it): ${eline[$i]%%: *}"
    fail=1
  fi
done

if [ "$fail" -ne 0 ]; then
  echo "  models/ and settings/ are data: move the type down, the function up, or invert with a trait."
  echo "  A reference that cannot go without changing a stored or wire format goes in $allow, with a reason."
else
  echo "layering check: OK"
fi
exit "$fail"
