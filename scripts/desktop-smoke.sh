#!/usr/bin/env bash
# Desktop smoke test: start the real desktop app, run scripted turns in it,
# and check what it did. No model, no key, no network.
#
#   scripts/desktop-smoke.sh                 every scenario
#   scripts/desktop-smoke.sh answer excel    some of them
#   scripts/desktop-smoke.sh --app PATH …    a specific chatty binary
#
# It reuses the animation recorder's driver (scripts/animations/record.sh):
# the app runs in a virtual X display with software rendering and a throw-away
# HOME, against a scripted stand-in for Ollama, driven with xdotool. Nothing
# is recorded. After a scenario's steps, scripts/desktop-smoke/check.py judges
# the run from what it left behind: the app still running, no panic in its
# log, the tools it offered the model, what its tools returned, what it saved,
# the files in the workspace. Pixels are never compared; the last frame is
# kept for a person to glance at (target/desktop-smoke/<scenario>/final.png).
#
# A scenario is scripts/desktop-smoke/scenarios/<name>/ with the recorder's
# files (scenario.json, steps.sh, optional workspace/, profile/, setup.sh)
# plus expect.json (see check.py).
#
# Needs: xvfb openbox xdotool ffmpeg imagemagick x11-apps mesa-vulkan-drivers
# python3, and a built app (cargo build -p chatty-gpui).
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
SCEN="$HERE/desktop-smoke/scenarios"
WORK="${DESKTOP_SMOKE_WORK:-$ROOT/target/desktop-smoke}"

APP_ARGS=()
NAMES=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --app) APP_ARGS=(--app "$2"); shift 2 ;;
    -h|--help) sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) NAMES+=("$1"); shift ;;
  esac
done
if [[ ${#NAMES[@]} -eq 0 ]]; then
  for d in "$SCEN"/*/; do NAMES+=("$(basename "$d")"); done
fi

failed=()
start=$SECONDS
for name in "${NAMES[@]}"; do
  [[ -f "$SCEN/$name/expect.json" ]] || { echo "not a smoke scenario: $name" >&2; failed+=("$name"); continue; }
  steps=0
  "$HERE/animations/record.sh" --no-video --scenarios "$SCEN" --work "$WORK" "${APP_ARGS[@]}" "$name" || steps=$?
  if python3 "$HERE/desktop-smoke/check.py" --run-dir "$WORK/$name" --expect "$SCEN/$name/expect.json" \
      && [[ $steps -eq 0 ]]; then
    echo "PASS  $name"
  else
    [[ $steps -eq 0 ]] || echo "  FAIL  the scenario's steps did not finish (exit $steps)"
    echo "FAIL  $name   (logs: $WORK/$name)"
    failed+=("$name")
  fi
done

echo
echo "desktop smoke: $(( ${#NAMES[@]} - ${#failed[@]} )) of ${#NAMES[@]} passed in $(( SECONDS - start ))s"
if [[ ${#failed[@]} -gt 0 ]]; then
  echo "failed: ${failed[*]}"
  exit 1
fi
