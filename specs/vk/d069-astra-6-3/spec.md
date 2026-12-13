# Feature Specification: GPT-6.3 Astra in the Codex picker

**Feature dir**: `specs/vk/d069-astra-6-3/`
**Status**: Draft

## Summary

OpenAI released GPT-6.3 Astra for Codex on 2026-12-13. The current Codex
selector lists it first and marks it the default. It also introduces a new
reasoning level, "Persistent" ("keep working on long-running tasks"). Vibe
Kanban's Codex dropdown stops at GPT-6.2 Astra, so users can't pick the newest
model from Vibe Kanban. This feature adds GPT-6.3 Astra with exactly the
reasoning levels Codex offers for it. A chosen level, including Persistent,
must actually reach Codex.

## User Stories

- As a Vibe Kanban user, I want GPT-6.3 Astra as the newest entry in the
  Codex dropdown, so I can use the newest model as I can in Codex itself.
- As a user picking a reasoning level for GPT-6.3 Astra, I want every level
  Codex offers for it (Low through Ultra, plus Persistent) in the usual
  low-to-high order, so the menu reads the same as Codex's.
- As a user who selects Persistent, I want the turn to run with Persistent,
  not silently with Codex's default level.
- As a user of older models, I want their entries and reasoning levels
  unchanged, so my saved choices keep working.

## Functional Requirements

- FR-1: The Codex catalog lists GPT-6.3 Astra (label "GPT-6.3 Astra") first,
  ahead of all existing entries. Every existing entry stays, in its current
  order. The picker's existing bottom-aligned recency rule then renders
  catalog-first nearest the trigger, as it does for every executor.
- FR-2: GPT-6.3 Astra offers exactly these reasoning levels: Low, Medium, High,
  Extra High, Max, Ultra and Persistent, in that order.
- FR-3: No other model offers Persistent. Codex does not list it for any other
  model.
- FR-4: A turn started with Persistent (or any effort) selected runs at that
  effort. Setting it on the thread is not enough; every turn must carry it.
  Saving and reloading that choice keeps it.
- FR-5: Configuration schemas and generated types that list reasoning levels
  include Persistent, so a profile that stores it loads without error.

## Out of Scope

- Upgrading the deployed Codex runtime. The deployed CLI (0.171.0) rejects
  GPT-6.3 Astra, and the runtime pin lives in the shared homelab repository.
  That change needs separate operator approval. It does gate when the feature
  is useful (see Open Questions).
- Removing GPT-5.6 Sol or Terra. Codex now hides both, but nobody asked for
  their removal.
- Fetching the model list at runtime, or changing the default model.

## Acceptance Criteria

- [ ] The discovered Codex catalog test asserts 11 entries, with
      `gpt-6.3-astra` / "GPT-6.3 Astra" first and levels
      `low, medium, high, xhigh, max, ultra, persistent`. The other ten
      entries are unchanged.
- [ ] Applying a picker selection with reasoning `persistent` produces a
      Codex thread config with `model_reasoning_effort = "persistent"`.
- [ ] Reasoning options built from names order `… max, ultra, persistent`
      and are labelled "Ultra" and "Persistent".
- [ ] `pnpm run generate-types:check` passes with Persistent in
      `shared/types.ts` and the Codex schema.
- [ ] A one-word smoke turn on GPT-6.3 Astra succeeds on a Codex CLI that
      lists the model (0.177.4), at both a standard level and Persistent.

## Clarifications (2026-12-13)

- **Q: Should GPT-6.3 Astra become VK's default Codex model?** No change
  needed. VK keeps Default implicit (`wiki/executor-model-catalogs.md`). With
  no explicit model, Codex picks its own default, which is GPT-6.3 Astra on a
  client that lists it.
- **Q: Merge before the deployed runtime is upgraded?** Follow the `vk/b1ec`
  precedent: the catalog ships only once the deployed CLI can run the model.
  Implementation, review and the PR go ahead. The merge waits for an
  operator-approved homelab Codex upgrade (≥ 0.177.4), or for the operator to
  explicitly accept merging first.

## Open Questions

- Operator decision (outside this repo): approve bumping the shared homelab
  `pkgs/codex` pin from 0.171.0 to ≥ 0.177.4, or merge the catalog ahead of it.
