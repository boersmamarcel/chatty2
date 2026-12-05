# AGE-2577: move the browser session and tools into chatty-browser

A MOVE and nothing else. May change only: crates/chatty-browser/, crates/chatty-core/,
Cargo.toml, Cargo.lock, docs/, docs-site/src/SUMMARY.md, AGENTS.md.

## Acceptance criteria
- New workspace crate chatty-browser depends on chatty-tool-api and chatty-guard, never on
  chatty-core or chatty-secrets (`cargo tree -p chatty-browser -e normal` shows neither).
- `git mv`: services/browser/, tools/browser_tools.rs, tests/browser_live.rs (21 live tests
  stay). tools/browser_use_tool.rs only if it has no other tie to chatty-core.
- chatty-core keeps its `browser` feature, forwards it to chatty-browser, re-exports the moved
  modules at their old paths; chatty-tui's and hive's `browser` features work unchanged.
- Tool names, descriptions, schemas, order unchanged; prompt-surface.lock and
  crates/chatty-core/schema/ untouched.
- Fence test in chatty-browser: no chatty-core, no chatty-secrets.
- docs/workspace-crate-split.md updated.
- Real diff under 300 lines (stop and report if over 600).

## Steps
1. [x] Create crates/chatty-browser, add to workspace, git mv the files, fix paths, cargo check -p chatty-browser (commit: see git log, "Move the browser into chatty-browser (step 1)")
2. [ ] chatty-core: depend on chatty-browser, forward `browser`, re-export at old paths; SavedSession re-exported from chatty-browser; check with and without the feature
3. [ ] Fence test crates/chatty-browser/tests/no_heavy_deps.rs
4. [ ] Update docs/workspace-crate-split.md (AGENTS.md / SUMMARY.md only if needed)
5. [ ] Run the check commands once at the end
