# AGE-3477 — verification of the Edit Model form (ModelForm)

## Results

| Step | Command | Result |
|---|---|---|
| 1 | `cargo check -p chatty-gpui --tests` | PASS, no warnings (27m29s cold build, mostly bundled DuckDB C++; not a hang) |
| 2 | `cargo fmt --all` | PASS, no changes |
| 3 | `cargo test -p chatty-gpui models_page -- --test-threads=1` | BLOCKED (environment): link fails, `rust-lld: unable to find library -lxcb / -lxkbcommon / -lxkbcommon-x11`. Failed twice (all targets; then `--bin chatty`). No `libxkbcommon-x11*` on the VM, no `-dev` .so symlinks, no sudo, no apt lists, no network. |
| 4 | `cargo clippy -p chatty-gpui --all-targets -- -D warnings` | PASS (clippy does not link) |

## Code review of dialogs.rs (by reading the code)

- No `parse::<` left in dialogs.rs (`grep` finds nothing); all parsing is in `model_form.rs`.
- On Save, `form.apply(&stored_model)` returns `Err(message)`, which goes to `window.push_notification(message, cx); return;`. The return comes before `update_model` and `close_dialog`, so the dialog stays open.
- Element ids (`edit-model-form`, `model-tabs`, `cancel`, `save`), labels and field order are the same as on origin/main. The diff only touches the Save handler and removes `model_id_for_update`. The id now comes from `..stored.clone()`, which the test `fields_the_form_does_not_show_survive` checks.
- If no provider is chosen, the stored provider is used (`unwrap_or_else(|| stored.provider_type.clone())`), not OpenRouter.

## Mutation checks — NOT RUN (tests cannot link)

No measured results. These are the tests the mutations should break, read from the code:

1. Make an unreadable number return `None` (`optional_decimal` / `optional_whole` `_ => Ok(None)`):
   should fail `temperature_table`, `top_p_table`, `max_tokens_table`,
   `max_context_window_table`, `input_price_table`, `output_price_table`.
2. Use OpenRouter when no provider is chosen (`unwrap_or(ProviderType::OpenRouter)`):
   should fail `no_provider_chosen_keeps_the_stored_azure_model`,
   `no_provider_chosen_keeps_an_ollama_model`,
   `the_api_version_is_set_changed_and_cleared_for_azure`, `other_extra_params_survive`.

To finish: on a machine with `libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev`, run step 3 and both mutations.
