# Tasks: GPT-6.3 Astra in the Codex picker

**Plan**: `./plan.md`

Dependency-ordered. `[P]` = touches files independent of other `[P]` tasks in
the same layer.

## Layer 1 — failing tests

- [x] T001 [P] Extend `discovered_models_match_current_chatgpt_catalog` to the
      11-entry contract and add `persistent_reasoning_override_reaches_thread_config`
      — `crates/executors/src/executors/codex.rs` (tests module)
- [x] T002 [P] Add a `#[cfg(test)]` module asserting `from_names` orders
      `… max, ultra, persistent` with labels "Ultra" / "Persistent"
      — `crates/executors/src/model_selector.rs`
- [x] T003 Run `cargo test -p executors` filtered to the new tests; confirm
      they fail (depends on T001, T002)

## Layer 2 — implementation

- [x] T004 [P] Add `ReasoningEffort::Persistent`, the
      `persistent_reasoning_options` list, and the `gpt-6.3-astra` entry first
      — `crates/executors/src/executors/codex.rs` (depends on T003)
- [x] T005 [P] Rank `ultra` → 6, `persistent` → 7 —
      `crates/executors/src/model_selector.rs` (depends on T003)

## Layer 3 — generated artifacts

- [x] T006 `pnpm run generate-types` → `shared/types.ts`,
      `shared/schemas/codex.json` (depends on T004)

## Layer 4 — verification

- [x] T007 `cargo test -p executors`, `cargo clippy -p executors --all-targets`,
      `pnpm run generate-types:check`, `pnpm run check` (frontend type check),
      `pnpm run format`, `git diff --check` (depends on T005, T006)
- [x] T008 Record results and runtime smoke evidence in
      `specs/vk/d069-astra-6-3/verification.md` (depends on T007)
