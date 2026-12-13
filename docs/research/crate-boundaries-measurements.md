# Crate boundaries: build measurements

**When to read this:** You are moving code out of `chatty-core` into its own
crate and need the numbers the move has to stay near, or you want to know what
an earlier move gained.

`chatty-core` is being split at its edges (guards, secrets, document tools,
browser). Every phase of that work records one row here, so that each phase is
judged on what it measured and no speed-up is assumed. Add a row with:

```bash
scripts/measure-build.sh --label "<phase or reason>"
```

The script builds from cold in a scratch directory, so a row costs several
minutes and a few GB. It is never run in CI. Rows from different machines, or
with a different `jobs` value, are not comparable; say so in the label when a
row was taken elsewhere.

## What the columns mean

| Column | Meaning |
| -- | -- |
| cold check | `cargo check -p chatty-core` with an empty build directory, seconds. Mostly dependencies |
| re-check services / tools | the same after a one-line edit in `services/`, then in `tools/`, seconds. The inner loop |
| test build | `cargo test -p chatty-core --lib --no-run`, seconds |
| peak GB | largest resident memory of a single process during the test build (the linker or `rustc`) |
| test bin MB | size of the `chatty-core` unit-test binary |
| lines | lines of Rust under `crates/chatty-core/src` |

## Rows

| date | commit | label | jobs | cold check s | re-check services s | re-check tools s | test build s | peak GB | test bin MB | lines |
| -- | -- | -- | -- | -- | -- | -- | -- | -- | -- | -- |
| 2026-12-05 | `fb299d31` | phase 0 baseline | 12 | 140 | 6 | 6 | 164 | 5.1 | 877 | 187540 |
| 2026-12-12 | `2559e88b` | m run 1, quiet machine | 12 | 271 | 6 | 5 | 173 | 5.1 | 866 | 155986 |
| 2026-12-12 | `fb299d31` | b run 1, quiet machine | 12 | 144 | 8 | 6 | 176 | 5.1 | 877 | 187540 |
| 2026-12-12 | `2559e88b` | m run 2, quiet machine | 12 | 135 | 5 | 5 | 161 | 5.1 | 866 | 155986 |
| 2026-12-12 | `fb299d31` | b run 2, quiet machine | 12 | 142 | 8 | 7 | 271 | 5.1 | 877 | 187540 |
| 2026-12-12 | `2559e88b` | m run 3, quiet machine | 12 | 331 | 6 | 6 | 200 | 5.1 | 866 | 155986 |
| 2026-12-12 | `fb299d31` | b run 3, quiet machine | 12 | 149 | 7 | 7 | 193 | 5.1 | 877 | 187540 |

The six 2026-12-12 rows alternate main (`2559e88b`, after the moves) and the
baseline commit (`fb299d31`) on the same machine. The load average before each
row is in `claudeworkingdir/crate-boundaries/measure-1212/rows.txt` on
marcel-beast. Runs m3 and b3 were taken under load (above 16) and are not
comparable with the others.

## What the project gained (2026-12-13)

- **Size:** `chatty-core` went from 187,540 lines to 155,986. The guards, the
  secret store, the tool contract, the document tools and the browser are
  crates of their own now, so a parser or the browser compiles without the
  secret store on its dependency path.
- **Inner loop:** a one-line edit in `services/` or `tools/` re-checks in 5 to
  6 s, against 6 to 8 s at the baseline. The cold check and the test build did
  not get faster, because they are dominated by dependencies.
- **Test binary:** 866 MB against 877 MB, about the same.
- **Behaviour:** the final regression run (`regression-sonnet55-final-20261212-2559e88b`)
  passed 83 of 95 gated tasks, against 74 at the baseline, with no task broken
  under the three re-run rule. The rise comes from other chatty2 work in the
  same period, not from moving code. The five file splits of 12 and 13 December (#1714,
  #1716–#1719) came after that run. Each was gated by the move checks and the
  suite smoke status in its own pull request.
