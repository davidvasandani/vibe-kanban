# Technical Spec: GPT-6.3 Astra in the Codex model picker

Task: `vk/d069-astra-6-3` ("Astra 6.3 — it was released today", 2026-12-13).

## Problem

OpenAI released GPT-6.3 Astra for ChatGPT-Codex today. Vibe Kanban's Codex
picker (`crates/executors/src/executors/codex.rs`, `discover_options`) is a
hard-coded, ordered catalog whose newest entry is GPT-6.2 Astra, so the model
cannot be selected.

## Evidence (gathered 2026-12-13)

Method from `wiki/executor-model-catalogs.md`: latest `@openai/codex` from npm
(0.177.4, published 2026-12-12) unpacked into an isolated directory, run as
`app-server` with a scoped `CODEX_HOME` whose `auth.json` symlinks the shared
credential, `model/list {includeHidden: true}`.

| Source | `gpt-6.3-astra` |
| --- | --- |
| 0.177.4 `model/list` | visible, `isDefault: true`, efforts `low medium high xhigh max ultra persistent`, default effort `medium`, description "Our most capable and intuitive model." |
| 0.171.0 (deployed `VIBE_CODEX_COMMAND`) `model/list` | absent |
| 0.177.4 `codex exec -m gpt-6.3-astra` (low, persistent) | `pong` — OK |
| 0.171.0 `codex exec -m gpt-6.3-astra` | `ERROR: The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.` |

`persistent` is a new effort: "Keep working on long-running tasks". Every
other visible record is unchanged except that `gpt-5.6-sol` and
`gpt-5.6-terra` are now `hidden: true` on both clients.

## Design

1. Add `ModelInfo { id: "gpt-6.3-astra", name: "GPT-6.3 Astra" }` as the
   first catalog entry (newest version first, Astra tier first — the ordering
   rule recorded by `vk/b1ec-align-codex-mode`).
2. Its reasoning options are `low, medium, high, xhigh, max, ultra,
   persistent` — straight from `supportedReasoningEfforts`.
3. Add `ReasoningEffort::Persistent` (kebab-case `persistent`) to VK's Codex
   config enum so `apply_overrides` accepts the picker selection
   (`ReasoningEffort::from_str` silently drops unknown IDs today) and
   `build_config_overrides` sends `model_reasoning_effort = "persistent"`.
   The vendored protocol (`codex-protocol` 0.144.1) already decodes unknown
   efforts as `ReasoningEffort::Custom(String)`, so log normalisation needs no
   change.
4. Rank `ultra` (6) and `persistent` (7) in
   `ReasoningOption::from_names_with_labels`. Without ranks, unranked IDs sort
   alphabetically by label, putting "Persistent" before "Ultra"; the selector
   order is `… max, ultra, persistent`.
5. Regenerate `shared/types.ts` and `shared/schemas/codex.json` with
   `pnpm run generate-types` (do not hand-edit).

## Out of scope (reported, not changed)

- **Deployed Codex CLI.** The deployed 0.171.0 rejects the model, so the
  picker entry only works once the homelab `pkgs/codex/package.nix` pin
  moves to ≥ 0.177.4. That pin is shared by every host (homelab #1815), so
  it is another service's change and needs explicit operator approval.
  Until then, picking GPT-6.3 Astra fails at turn start with the error above.
- **GPT-5.6 Sol / Terra now hidden.** The catalog rule says hidden models are
  not advertised, but removing them was not requested and would strand saved
  selections; flag for a follow-up.
- No CLI pin bump in this repo (Renovate-managed npx pin).
- No dynamic `model/list` fetch.

## Acceptance

- `discovered_models_match_current_chatgpt_catalog` asserts the exact 11-entry
  ordered catalog with `gpt-6.3-astra` first and its 7 efforts in order.
- A unit test proves `apply_overrides` with `reasoning_id = "persistent"` sets
  `model_reasoning_effort` and that the thread-start config carries
  `"persistent"`.
- A unit test proves `from_names` orders `… max, ultra, persistent`.
- `cargo test -p executors`, `pnpm run generate-types:check`, `pnpm run
  format`, clippy on `executors` pass.
