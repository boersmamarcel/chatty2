# AGE-2578: move behaviour out of data modules

`models/` and `settings/` in `crates/chatty-core/src` must stop referencing
`crate::services`, `crate::tools`, `crate::factories`, `crate::session`.
No behaviour changes, same serialized forms, every public path stays
(re-export at the old path when an item moves).

May change only: `crates/chatty-core/` (not `schema/`, not
`src/factories/agent_factory/preamble_builder.rs`, not `agents/`), `scripts/`,
`docs/`, `AGENTS.md`. Never touch `.github/`, `prompt-surface.lock`, other crates.
Current branch only; commit, never push.

## Acceptance criteria

1. `scripts/check-layering.sh` reports nothing outside the allow-list and is run
   from `scripts/ci-checks.sh` (one added line, nothing in workflow files).
2. `check-test-count.sh` and `check-lock-diff.sh` pass.
3. `prompt-surface.lock`, `crates/chatty-core/schema/` and consumer crates untouched.
4. `cargo fmt --check` clean, `cargo test -p chatty-core --lib` passes.
5. References that cannot go without changing a stored/wire format go on the
   allow-list with one reason per line. If more than 5 need a trait or the diff
   exceeds 800 lines: do the simple ones, allow-list the rest with reason "follow-up".

## Steps

Marks: [ ] open, [~] in progress, [x] done (with commit).

- [x] 1. Write `scripts/check-layering.sh` + `scripts/check-layering.allow`
      (`path-or-pattern: reason` per line) and scan. commit: see `git log` (this step's commit)
- [x] 2. Add one line to `scripts/ci-checks.sh`. commit: see `git log` (steps 2+4 commit)
- [x] 3. Remove references in `models/` (move type down / function up / trait inversion, with re-exports).
- [x] 4. Remove references in `settings/`. commit: see `git log` (steps 2+4 commit)
- [x] 5. Allow-list the remainder with reasons.
- [ ] 6. Final checks (fmt, test-count, lock-diff, `cargo test -p chatty-core --lib`, untouched paths).

Fix round 1: allow-list entries are per reference (file + substring), stale entries fail.
