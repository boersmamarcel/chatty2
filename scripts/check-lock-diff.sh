#!/usr/bin/env bash
# Move check C5: moving code between crates changes no third-party dependency.
#
# Compares `Cargo.lock` of two commits. Workspace members (packages with no
# `source`) may come and go; every package from a registry or git must be the
# same name, version, source and checksum in both.
#
# Usage: scripts/check-lock-diff.sh <base> <head>
#   e.g. scripts/check-lock-diff.sh origin/main HEAD
set -euo pipefail
cd "$(dirname "$0")/.."

if [ $# -ne 2 ]; then
  sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi

# A queue worker's VM has no route to GitHub and may not hold the base ref. There the
# comparison is CI's job (`move-checks`); here it says so and passes. In CI a missing
# ref is an error.
for ref in "$1" "$2"; do
  if ! git rev-parse --verify --quiet "$ref^{commit}" >/dev/null; then
    if [ -n "${CI:-}" ]; then
      echo "unknown commit: $ref" >&2
      exit 2
    fi
    echo "skipped: $ref is not in this checkout. CI's move-checks job runs this comparison."
    exit 0
  fi
done

python3 - "$1" "$2" <<'PY'
import re, subprocess, sys

base, head = sys.argv[1], sys.argv[2]


FIELD = re.compile(r'^(name|version|source|checksum) = "(.*)"$')


def third_party(rev):
    # Cargo.lock is regular enough to read by hand (one `key = "value"` per
    # line inside each `[[package]]`), which keeps this free of a TOML module.
    text = subprocess.check_output(['git', 'show', f'{rev}:Cargo.lock']).decode()
    sourced, members = set(), []
    for block in text.split('[[package]]')[1:]:
        p = {}
        for line in block.splitlines():
            m = FIELD.match(line)
            if m:
                p[m.group(1)] = m.group(2)
        if 'source' in p:
            sourced.add((p['name'], p['version'], p['source'], p.get('checksum', '')))
        else:
            members.append(p['name'])
    return sourced, sorted(members)


b, b_members = third_party(base)
h, h_members = third_party(head)
gone, new = sorted(b - h), sorted(h - b)
for label, rows in (('REMOVED', gone), ('ADDED', new)):
    for name, version, source, _ in rows:
        print(f'{label}: {name} {version} ({source})')
added_members = sorted(set(h_members) - set(b_members))
removed_members = sorted(set(b_members) - set(h_members))
if added_members:
    print('workspace members added: ' + ', '.join(added_members))
if removed_members:
    print('workspace members removed: ' + ', '.join(removed_members))
if gone or new:
    print('lock-diff check: FAILED. A move pull request adds, removes or '
          'bumps no third-party package.')
    sys.exit(1)
print(f'lock-diff check: OK ({len(h)} third-party packages unchanged)')
PY
