# Prior knowledge: GPT-6.3 Astra

Knowledge base searched: `wiki/INDEX.md`, `wiki/executor-model-catalogs.md`,
`wiki/model-picker-preferences.md`, plus prior specs
`specs/vk/b1ec-align-codex-mode/` and `specs/vk/3ffa-upgrade-codex-mo/`.

## Directly applicable

- **Catalog is authoritative and hard-coded.** The Codex picker is the ordered
  `ModelSelectorConfig.models` vector in `codex.rs::discover_options`; the
  frontend has no duplicate list (`executor-model-catalogs.md`).
- **Target the current selector, not the deployed CLI.** The ChatGPT backend
  gates `model/list` *and* model acceptance by `client_version`. PR #404 got
  this wrong by reading the deployed CLI's list. Refresh by running the latest
  `@openai/codex` `app-server` with a scoped `CODEX_HOME` (symlinked
  `auth.json`), `model/list {includeHidden: true}`, advertise visible entries,
  take efforts from `supportedReasoningEfforts`.
- **Ship gate.** Smoke-test new IDs on the deployed `$VIBE_CODEX_COMMAND`; an
  old client fails, and then the homelab `pkgs.codex` runtime must be upgraded
  before the catalog ships — "an operator decision outside this repository".
  In `vk/b1ec` the catalog PR merged only after 0.171.0 was deployed.
- **Ordering.** Newest version first, then tier Astra > Sol > Terra > Luna.
- **Exact ordered regression test** over IDs, labels and effort IDs
  (`discovered_models_match_current_chatgpt_catalog`) — update it consciously.
- **Don't bundle a CLI bump** with a catalog refresh; the npx pin is
  Renovate-managed.
- **Rebuilds must not drop models nobody retired**; removing aliases/models
  can strand saved selections (the picker synthesises an entry without
  reasoning options).

## New this time (not in the KB)

- A new effort value, `persistent`, appears only on GPT-6.3 Astra. VK's own
  `ReasoningEffort` enum has no such variant, and `apply_overrides` silently
  ignores reasoning IDs it cannot parse — so a picker-only change would show
  the option but never send it.
- `ReasoningOption::from_names_with_labels` ranks only `none…max`; unranked IDs
  sort by label, which would put "Persistent" before "Ultra".
- GPT-5.6 Sol/Terra turned hidden in `model/list` (both 0.171.0 and 0.177.4).
