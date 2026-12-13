# Implementation plan: GPT-6.3 Astra

1. **Tests first** (`crates/executors`):
   - Extend `discovered_models_match_current_chatgpt_catalog` with
     `("gpt-6.3-astra", "GPT-6.3 Astra", [low … ultra, persistent])` first.
   - Add `persistent_reasoning_override_reaches_thread_config`: `apply_overrides`
     with `reasoning_id: "persistent"` → `model_reasoning_effort ==
     Some(Persistent)` and thread-start config
     `model_reasoning_effort == "persistent"`.
   - Add a `model_selector` test that `from_names` keeps
     `… max, ultra, persistent` order and labels `Ultra` / `Persistent`.
   - Run them; confirm they fail.
2. **Enum:** add `Persistent` to `ReasoningEffort` in `codex.rs`.
3. **Ranking:** `ultra => 6`, `persistent => 7` in `from_names_with_labels`.
4. **Catalog:** a `persistent_reasoning_options` list and the new
   `ModelInfo` as the first entry.
5. **Types:** `pnpm run generate-types` (updates `shared/types.ts`,
   `shared/schemas/codex.json`).
6. **Verify:** `cargo test -p executors`, `cargo clippy -p executors`,
   `pnpm run generate-types:check`, `pnpm run format`, `git diff --check`.
7. **Record** results in `verification.md`; flag the homelab Codex pin
   (deployed 0.171.0 rejects the model) for operator approval before merge.
