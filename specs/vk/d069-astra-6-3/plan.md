# Implementation Plan: GPT-6.3 Astra in the Codex picker

**Spec**: `./spec.md`
**Status**: Draft

## Technical Context

Rust executors crate (`crates/executors`). ts-rs and schemars generate
`shared/types.ts` and `shared/schemas/codex.json`. Codex runs as
`codex app-server --strict-config`. VK passes the effort as the config
override `model_reasoning_effort`. The vendored protocol crates are pinned at
`rust-v0.144.1`, and their `ReasoningEffort` has a `Custom(String)` catch-all.
The frontend renders the discovered catalog as-is and keeps no model or effort
list of its own.

## Architecture & Approach

| FR | Change | File |
| --- | --- | --- |
| FR-1, FR-2, FR-3 | New first `ModelInfo` `gpt-6.3-astra` / "GPT-6.3 Astra", with a `persistent_reasoning_options` list (ultra list + `Persistent`) used only by this entry | `crates/executors/src/executors/codex.rs` (`discover_options`) |
| FR-2 order | Rank `ultra` → 6 and `persistent` → 7 in `from_names_with_labels` | `crates/executors/src/model_selector.rs` |
| FR-4 | `ReasoningEffort::Persistent`, so `ReasoningEffort::from_str("persistent")` succeeds in `apply_overrides`, and `build_config_overrides` emits it through `AsRef` | `codex.rs` (enum) |
| FR-5 | `pnpm run generate-types` | `shared/types.ts`, `shared/schemas/codex.json` |

Log normalisation (`codex/normalize_logs.rs`) reads the protocol's own
`ReasoningEffort`, so it needs no change. The `/status` slash command
(`codex/slash_commands.rs:374`) prints the configured effort through the
same enum, so it needs no change either.

## Data Model

One enum variant added. See `contracts/codex-model-catalog.md`. Nothing is
persisted or migrated. Existing stored values are a subset of the new enum.

## Contracts

`contracts/codex-model-catalog.md`: the exact ordered catalog.

## Research Notes

See `research.md`.

## Constitution Check

- II: the exact catalog test, a persistent-override test and an ordering test.
- III/VI: extends the existing catalog, enum and ranking. No new plumbing and
  no runtime fetch.
- IX: efforts come from vendor `model/list`. Unknown efforts in output still
  degrade safely (`Custom`).
- L: no entry removed.
- XXI: the consumer (`apply_overrides`) accepts every effort the picker emits.
- Ship gate (the `vk/b1ec` review note): merging waits on the deployed CLI,
  as recorded in the spec clarifications.

## Risks & Dependencies

- **Deployed CLI 0.171.0 rejects the model.** It depends on an operator-approved
  homelab bump to ≥ 0.177.4.
- Under `--strict-config`, 0.171.0 might reject `model_reasoning_effort =
  "persistent"` at config parse time. Only GPT-6.3 Astra offers it, and that
  model already needs the newer CLI, so this adds no new exposure. We verify
  0.177.4 accepts it.
- Adding an enum variant widens the TS union. Frontend code that switches
  exhaustively over `ReasoningEffort` would fail to type-check. `pnpm run
  check` covers that.
