#!/usr/bin/env bash
# Wait until a commit has a status with the given context, then pass or fail with it.
#
#   scripts/wait-for-status.sh <context> <sha> [seconds, default 5400]
#
# Used by CI on `-move-` branches: the joint suite's smoke tier cannot run in
# this public repository's CI (the suite is private and needs Docker tasks),
# so a watcher on the maintainer's machine runs it against the pull request's
# commit and posts a commit status `suite-smoke`. This step makes the required
# `test` job wait for that verdict, so a move is not merged without it.
# Needs `gh` and GH_TOKEN; reads only.
set -euo pipefail

context="${1:?context}"
sha="${2:?commit sha}"
limit="${3:-5400}"
repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY}"
deadline=$(( SECONDS + limit ))

while :; do
  # Newest status of this context first.
  line="$(gh api "repos/$repo/commits/$sha/statuses" --paginate \
    --jq "[.[] | select(.context == \"$context\")][0] | select(. != null) | \"\(.state)\t\(.description // \"\")\t\(.target_url // \"\")\"" \
    2>/dev/null || true)"
  state="${line%%$'\t'*}"
  case "$state" in
    success) echo "$context: success. ${line#*$'\t'}"; exit 0 ;;
    failure|error) echo "$context: $state. ${line#*$'\t'}" >&2; exit 1 ;;
    pending) echo "$context: pending ($(( deadline - SECONDS )) s left)" ;;
    *) echo "$context: no status yet ($(( deadline - SECONDS )) s left)" ;;
  esac
  if (( SECONDS >= deadline )); then
    echo "$context: no verdict on $sha after $limit s. Is the watcher running?" >&2
    exit 1
  fi
  sleep 60
done
