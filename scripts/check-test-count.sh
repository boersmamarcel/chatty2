#!/usr/bin/env bash
# Move check C2: no test disappears when code moves between crates.
#
# Compares the test functions of two commits by NAME, not by path, so a test
# that moved to another file or crate still counts as the same test. Fails
# when a name is in <base> more often than in <head>, or when <head> has more
# `#[ignore]` attributes than <base>. Reads the tree with `git grep`, so it
# needs no build and runs in seconds.
#
# Usage: scripts/check-test-count.sh <base> <head>
#   e.g. scripts/check-test-count.sh origin/main HEAD
#
# It sees `#[test]`, `#[tokio::test]`, `#[gpui::test]` and `#[rstest]` followed
# by a `fn`. It does not see tests a macro generates, nor a test that a `cfg`
# switches off: `cargo test -- --list` on both commits is the slow, exact form.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ $# -ne 2 ]; then
  sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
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
import collections, re, subprocess, sys

base, head = sys.argv[1], sys.argv[2]
ATTR = re.compile(r'#\[(?:tokio::|gpui::)?(?:test|rstest)\b[^\]]*\]')
FN = re.compile(r'\bfn\s+([A-Za-z_][A-Za-z0-9_]*)')
IGNORE = re.compile(r'#\[ignore\b')


def rust_files(rev):
    out = subprocess.check_output(
        ['git', 'ls-tree', '-r', '--name-only', rev, '--', 'crates', 'modules']
    ).decode()
    return [p for p in out.splitlines() if p.endswith('.rs')]


def scan(rev):
    names, ignored = collections.Counter(), 0
    files = rust_files(rev)
    # One `git cat-file --batch` for the whole tree: a `git show` per file is
    # too slow on 800 files.
    proc = subprocess.run(
        ['git', 'cat-file', '--batch'],
        input=''.join(f'{rev}:{p}\n' for p in files).encode(),
        check=True, stdout=subprocess.PIPE).stdout
    pos = 0
    for _ in files:
        end = proc.index(b'\n', pos)
        header = proc[pos:end].split()
        size = int(header[2])
        text = proc[end + 1:end + 1 + size].decode('utf-8', 'replace')
        pos = end + 1 + size + 1
        ignored += len(IGNORE.findall(text))
        for m in ATTR.finditer(text):
            fn = FN.search(text, m.end())
            if fn:
                names[fn.group(1)] += 1
    return names, ignored


b_names, b_ignored = scan(base)
h_names, h_ignored = scan(head)
missing = sorted((n, c - h_names[n]) for n, c in b_names.items() if c > h_names[n])
fail = False
if missing:
    fail = True
    print(f'TESTS MISSING in {head} (present in {base}):')
    for name, count in missing:
        print(f'  {name}' + (f'  (x{count})' if count > 1 else ''))
if h_ignored > b_ignored:
    fail = True
    print(f'MORE #[ignore]: {b_ignored} in {base}, {h_ignored} in {head}')
total_b, total_h = sum(b_names.values()), sum(h_names.values())
print(f'test functions: {total_b} in {base}, {total_h} in {head}; '
      f'#[ignore]: {b_ignored} -> {h_ignored}')
if fail:
    print('test-count check: FAILED. A move pull request deletes, renames or '
          'ignores no test.')
    sys.exit(1)
print('test-count check: OK')
PY
