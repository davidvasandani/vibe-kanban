# Executor model catalogs

Vibe Kanban's coding-agent model pickers are populated from each executor's
`StandardCodingAgentExecutor::discover_options` response. For Codex, the
authoritative catalog is the ordered `ModelSelectorConfig.models` vector in
`crates/executors/src/executors/codex.rs`; the frontend consumes that shared
response and should not maintain a duplicate model list.

Model refreshes are contract changes even though the data is hard-coded. Verify
provider-facing IDs and capability boundaries against a current authoritative
source. Codex's app-server `model/list` method is especially useful because it
returns visible/hidden state and supported reasoning efforts, while OpenAI's
official latest-model resolver and model reference cover newly announced models
that an older pinned CLI may not yet list.

Treat those sources as different compatibility boundaries. The picker's
target is the **current user-facing Codex selector**, not the deployed CLI's
list. The ChatGPT backend filters `model/list` *and* model acceptance by the
caller's `client_version`, so an old pinned CLI sees an old catalog. PR #404
read `model/list` from the deployed 0.155.1 and called GPT-6.2 "API-only".
The newer models were in fact ChatGPT-Codex models gated to newer clients
(`vk/b1ec-align-codex-mode`).

To refresh, download the latest `@openai/codex` into its own directory and
run its `app-server`. Use a scoped `CODEX_HOME` with `auth.json` symlinked to
the shared credential, so token rotation and the shared `models_cache.json`
stay untouched. Then `initialize` and query `model/list` with
`includeHidden: true`. Advertise only visible entries (`gpt-reserve` and
`codex-auto-review` are hidden), and take efforts from each record's
`supportedReasoningEfforts`. Then smoke-test every new ID with a one-word
`codex exec` on the **deployed** CLI (`$VIBE_CODEX_COMMAND`). An old client
gets `400 model_not_found` / `model_not_in_accessible_catalog`. In that case
the homelab `pkgs.codex` runtime must be upgraded before the catalog ships;
that is an operator decision outside this repository. In November 2026,
0.155.1 rejected gpt-6.2-* and gpt-6.1-*, while 0.171.0 listed and ran them.

Order is a judgement call. The Codex TUI `/model` picker renders backend
`priority` (6.2 Sol, 6.2 Astra, 6.1 Terra, 6.1 Sol, …). The selector the
operator supplied orders by version, then tier Astra > Sol > Terra > Luna, and
VK follows that. Re-check both on the next refresh.

Keep the catalog newest-first and distinguish the infrastructure-provided
Default choice from explicit model entries. When a supplied picker reference is
an exact current menu, remove superseded advertised entries rather than treating
the refresh as additive. Cover the result with an exact ordered regression test
over IDs, labels, and reasoning option IDs; this deliberately forces future
catalog changes to update the contract consciously.

Do not bundle a model-menu refresh with a hand-written Codex CLI bump. The CLI
pin is Renovate-managed, and protocol/dependency upgrades have a much larger
blast radius than discovery data.

## New effort values and the turn's collaboration mode

A refresh can add an effort as well as a model. GPT-6.3 Astra (0.177.4)
added `persistent` ("keep working on long-running tasks"), after `ultra`.
The picker's options alone are not enough, for three reasons:

- `Codex::apply_overrides` parses the picker's `reasoning_id` with VK's own
  `ReasoningEffort` enum and **silently ignores** IDs it doesn't know. Add the
  variant, then run `pnpm run generate-types`. Use a `//` comment on the
  variant, not `///`: a doc comment makes schemars split the enum into
  `oneOf`.
- `ReasoningOption::from_names` ranks known IDs and sorts unranked ones by
  label, so a new ID can land out of order ("Persistent" before "Ultra").
  Rank it.
- `from_names` marks `high` as default. `model/list` gives each model a
  `defaultReasoningEffort`, and 6.3 Astra's is `medium`. Set `is_default`
  from that record.

Until `vk/d069-astra-6-3`, every VK Codex turn ran at the model's default
effort, whatever the user picked. `turn/start` sends a `collaborationMode`
whose `settings` **replace** the thread's settings, and VK sent
`reasoning_effort: null`. `thread/start` reported the right effort, while the
rollout's `turn_context.effort` was `None`. The client now records the
`reasoning_effort` from the thread/start, fork or resume response and repeats
it in every mode. To verify an effort end to end, read `turn_context` from the
session rollout. The `thread/start` response or a `codex exec` smoke test
does not exercise this path. The app server needs the `experimentalApi`
capability for `collaborationMode`.

In December 2026, 0.171.0 neither listed nor ran `gpt-6.3-astra` ("not
supported when using Codex with a ChatGPT account"); 0.177.4 did both. The
same model/list marked `gpt-5.6-sol` and `gpt-5.6-terra` hidden. VK still
advertises them, pending a decision.

## Claude CLI upgrades

Claude's launch command, picker, and context-window inference are separate
contracts in `crates/executors/src/executors/claude.rs`. A host Nix package bump
alone does not affect VK's pinned npm launcher. When an explicitly authorized CLI
upgrade adds a model, update that launcher, the explicit catalog entry, and the
context mapping together. Retain earlier explicit models unless removal was
requested. The `opus` alias moved to Opus 5.5 in Claude Code 2.1.280. In
2.1.322, `fable`, `sonnet` and `haiku` moved to Fable 5.2, Sonnet 5.5 and Haiku
5.5 (`specs/vk/7c99-add-new-claude-m/verification.md`).

Before moving the pin, inspect the actual npm native artifact's embedded
JavaScript for timeout environment keys and background-tool wire names. SDK
schema titles are not wire names. Preserve old evidence as historical; document
the new artifact checksum and current checks (`specs/opus-5-5-verification.md`).

## Versioned labels and legacy aliases

Advertise explicit, versioned model IDs only (`claude-opus-5-5` → "Opus 5.5"),
and make the default an explicit ID too. A floating alias such as `opus`
silently changes meaning when the CLI pin moves, so a label like "Opus" never
says what runs. `opus[1m]` is redundant for current models, which already have
1M windows.

Removing aliases from `models` must not strand saved selections. Profiles and
session overrides may still carry `opus` and similar aliases. If the frontend
cannot match that ID, `appendPresetModel` synthesizes an entry with no
reasoning options, and the effort selector disappears. Instead, the executor
publishes `ModelSelectorConfig.model_aliases` (alias → advertised ID), and the
picker resolves saved IDs through `resolveModelAlias` before matching.
Launches still send the alias unchanged. Read the alias map from the pinned
CLI binary itself. Since about 2.1.32x the native artifact embeds a structured
catalog: a JSON-like array of `{id:"claude-…",family:…,context:{window:…},capabilities:[…]}`
records, followed by `aliases:{opus:{default:"claude-…",per_provider:{…}},…}`.
Read the first-party `default`, because VK runs first-party. Guard the map with
a test that fails when the pin moves.

## A CLI bump moves more aliases than the one you came for

Adding Fable 5.2 required Claude Code 2.1.321 or later. In 2.1.322 the same
alias table also moved `sonnet` → `claude-sonnet-5-5` and `haiku` →
`claude-haiku-5-5`. That change wasn't in the request, but a test requires every
alias target to be an advertised model. So any model that a moved alias now
points at has to join the catalog. Pointing the alias at the old model would be
false, and dropping the alias would make saved profiles render without an
effort selector. When you bump, diff the whole alias table, not only the family
you're adding. Then tell the user which shorthand selections changed model.

Derive per-model capabilities from the binary's `capabilities` and
`context.window`, not from name substrings. The old effort predicate
(`contains("opus"|"sonnet"|"fable")`) would have silently denied effort to
`claude-mythos-5-2` and `claude-haiku-5-5`, which both list `effort`,
`xhigh_effort` and `max_effort`. Moving `haiku` to Haiku 5.5 also moved the
alias from the 200K default to a 1M window. Mythos records have `null`
third-party provider IDs (first-party only), and the CLI defines **no** `mythos`
alias. Advertise the versioned ID only, and leave entitlement errors to the API.

## Rebuilding the catalog must not drop models nobody retired

When #329 rebuilt the Claude catalog around versioned IDs, it re-listed only the
current-generation models. Opus 4.8 silently disappeared even though the pinned
CLI still catalogs it and nobody asked for its removal. A stale test then
asserted a 200K window for `claude-opus-4-8`, contradicting the binary's
`context.window: 1e6, native_1m`. When you rebuild or refresh, diff the old
picker against the new one and carry over every explicit model the binary still
lists. Take each model's window from its catalog record, never from a guess
about its generation. Restored in `vk/a221-restore-opus-4-8`.

## A `claude-opus-4-8` 404 can come from the CLI, not the picker

Claude Code 2.1.281 and later retries a safety refusal on a hard-coded fallback
model. For Opus 5.5 it maps `cyber` → `claude-opus-4-8`, and `bio` /
`frontier_llm` → `claude-opus-5`. The stream shows
`System: model_refusal_fallback`, followed by "There's an issue with the
selected model (claude-opus-4-8)" when the account can't reach the fallback.
That error is the API's 404, relayed by the CLI. VK never sent that model and
can't change the map. Before changing the catalog, check the turn's log for
`model_refusal_fallback`. The CLI-side controls are
`CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK` and the `switchModelsOnFlag` setting.

## Contributed by

- `vk/094a-update-chatgpt-m`
- `vk/3ffa-upgrade-codex-mo`
- `vk/b1ec-align-codex-mode`
- `vk/d069-astra-6-3`

- `vk/129c-update-to-opus-5`
- `vk/6823-model-menu`
- `vk/7c99-add-new-claude-m`
- `vk/a221-restore-opus-4-8`
