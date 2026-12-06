#!/usr/bin/env bash
# Behavioral tests for scripts/check-move-deps.sh, on a throwaway repository.
# Run by scripts/ci-checks.sh; safe to run directly.
set -uo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/check-move-deps.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail=0
check() { # check <name> <command...>
  local name="$1"
  shift
  if "$@"; then echo "ok   $name"; else echo "FAIL $name"; fail=1; fi
}

cd "$work" && git init -q -b main .
mkdir -p src_crate/src/tools dst_crate/src
printf '[package]\nname = "src-crate"\n\n[dependencies]\nserde = "1"\nimage = "0.25"\n' >src_crate/Cargo.toml
printf '[package]\nname = "dst-crate"\n\n[dependencies]\nserde = "1"\n' >dst_crate/Cargo.toml
cat >src_crate/src/tools/pure.rs <<'RS'
use serde::Serialize;
use super::helper::x; // a comment naming crate::services::nothing is not an import
pub fn f() { let _ = std::mem::size_of::<u8>(); }
RS
cat >src_crate/src/tools/uses_core.rs <<'RS'
use crate::services::filesystem_service::Fs;
pub fn g() { src_crate::models::M::new(); }
RS
cat >src_crate/src/tools/uses_dep.rs <<'RS'
pub fn h() { let _ = image::open("x"); }
RS
cat >src_crate/src/tools/a.rs <<'RS'
use crate::tools::b::B;
RS
cat >src_crate/src/tools/b.rs <<'RS'
pub struct B;
RS

out="$("$SCRIPT" src_crate dst_crate src_crate/src/tools/pure.rs 2>&1)"
check "a file that imports nothing missing is a pure move (exit 0)" test "$?" -eq 0
check "it says so" grep -qx 'measured: pure move' <<<"$out"

out="$("$SCRIPT" src_crate dst_crate src_crate/src/tools/uses_core.rs 2>&1)"
check "a crate:: import that stays is not pure (exit 1)" test "$?" -eq 1
check "it names the module" grep -q 'needs crate::services::filesystem_service' <<<"$out"
check "it names the source crate path" grep -q 'needs src_crate::models::M' <<<"$out"

out="$("$SCRIPT" src_crate dst_crate src_crate/src/tools/uses_dep.rs 2>&1)"
check "a dependency the target lacks is not pure (exit 1)" test "$?" -eq 1
check "it names the dependency" grep -q 'needs dependency image' <<<"$out"

out="$("$SCRIPT" src_crate dst_crate src_crate/src/tools/a.rs 2>&1)"
check "an import of a module that stays is not pure" test "$?" -eq 1
out="$("$SCRIPT" src_crate dst_crate src_crate/src/tools/a.rs src_crate/src/tools/b.rs 2>&1)"
check "the same import is pure when both files move" test "$?" -eq 0

"$SCRIPT" src_crate dst_crate src_crate/src/tools/missing.rs >/dev/null 2>&1
check "a file that does not exist is an error, not a pass" test "$?" -ne 0

exit "$fail"
