# Progress

## 2026-12-06 step 1
- New crate chatty-browser (lib.rs, saved_session.rs); moved with git mv: services/browser/ -> src/browser/,
  tools/browser_tools.rs, tools/browser_use_tool.rs, tests/browser_live.rs.
- Ties to chatty-core and how each was resolved (all already in chatty-tool-api / chatty-guard except one):
  ToolError/map_tool_error, execution_approval_store, PendingArtifacts, ActOnSite/SiteMode/ApprovalMode/
  ApprovedBrowserAction -> chatty_tool_api; http_client, ssrf_guard -> chatty_guard.
  SavedSession lived only in chatty-core's execution_settings.rs: now defined in chatty-browser (unchanged code);
  step 2 must re-export it there.
- browser_use_tool.rs moved (only used http_client and ToolError). It is ungated in core, so it is ungated here.
- Heavy deps sit behind chatty-browser's `browser` feature (default on); core will use it like chatty-tools-docs.
- chatty-core does not compile until step 2 (it still names the removed modules).
- `cargo check -p chatty-browser` (default, --no-default-features, --tests) clean; cargo tree shows no chatty-core/chatty-secrets.

## 2026-12-06 steps 2-4
- chatty-core depends on chatty-browser (default-features = false); `browser = ["chatty-browser/browser"]`. Removed core's image, which, chromiumoxide deps (zip stays for `archive`).
- Re-exports: services::browser, tools::browser_tools (browser feature), tools::browser_use_tool, SavedSession in execution_settings.
- cargo check -p chatty-core, --features browser, chatty-tui --features browser: clean.
- Fence test tests/no_heavy_deps.rs passes. Docs: workspace-crate-split.md, AGENTS.md map, docs-site test.md browser_live path.
- Trouble: disk filled (30G target); removed target/debug/incremental, build with CARGO_INCREMENTAL=0.
