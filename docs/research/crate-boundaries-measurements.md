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
