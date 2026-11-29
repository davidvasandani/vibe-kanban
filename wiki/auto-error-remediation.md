# Auto error remediation: self-spawned agent work that cannot run away

When a coding-agent turn fails, VK can file an issue that carries the
configured pipelines and start an unattended workspace on it
(`Config.auto_error_remediation`, off by default). This page records the
design choices and gotchas that apply to any feature that spawns agents
without a human (VK constitution XLI).

## Trigger at `finalize_task`, hand off through a channel

`ContainerService::finalize_task` is the one place every exit path converges.
That includes the local exit monitor, the skipped-cleanup path, and worker
reconciliation (see [[agent-process-lifecycle]]). It already filters out
`Killed` (the user stopped the turn), `Interrupted` (a restart stopped it) and
`Indeterminate` (terminal evidence was lost), none of which is an agent
error. The trigger is `run_reason == CodingAgent && status == Failed`, and
nothing else.

`services` cannot call server route handlers, and finalization must not block
on remote HTTP. So `finalize_task` only does a non-blocking `broadcast::send`,
through the trait method `error_remediation_sender()`, which defaults to
`None`. `server::error_remediation` subscribes and does the I/O.
`ContainerService` has **no config accessor**, so the event is emitted
unconditionally and the consumer checks `enabled`. That also means toggling
the setting takes effect without a restart.

**Gotcha: subscribe before anything can fail.** A broadcast sent with no
receiver is lost. The consumer must subscribe immediately after
`DeploymentImpl::new`, before boot resumes interrupted coding agents
(`resume_interrupted_on_startup`); otherwise an early resumed failure is
dropped. This was Codex review round 1.

## Credit and usage failures are not code remediation

The server consumer reads the failed execution's normalized entries **before**
reserving a guard slot. Explicit exhausted-credit, quota, usage-limit and
rate-limit errors return without creating an issue, recording a recurrence,
starting a workspace, or consuming either remediation allowance.

`has_credit_or_usage_error` examines full `ErrorMessage` content. Never classify
from `extract_error_messages`: its five-message/2000-character bounds are for
issue presentation and can hide the relevant error. Do not match bare words
like `usage`, `quota`, `limit`, or HTTP 429, and do not scan ordinary assistant,
user or system messages. Known phrases and provider codes are matched
case-insensitively; new provider wording needs a regression fixture. Empty or
unavailable evidence retains existing remediation behavior.

**Normalizer gotcha:** Claude can first display an allowance error as assistant
text. Its terminal `Result` with `is_error` must also become an `ErrorMessage`
for both Claude and Amp, preserving `result`, `error`, and the `errors` array.
Previously only Amp emitted this evidence, so a classifier tested solely with
handmade error entries looked correct while Claude could still start auto-fix.
The regression test now runs actual result events through `ClaudeLogProcessor`
and the admission classifier, including successful prose mentioning credits.

**Claude limit wordings seen so far** (each is a fixture): `You've hit your
usage limit`, `You've hit your limit · resets 5pm`, `You have reached your
weekly limit`, and `You've hit your 5-hour limit · resets 6am (UTC)`. The last
one slipped through and filed a false auto-fix, because the qualifier list
before `limit` had only single words. That list is now explicit and admits up to
two entries: a numeric window (`5-hour`, `5 hour`, `24-hr`, `N days/weeks`),
`hourly`, `usage/weekly/monthly/daily/session`, and the model scopes
`opus/sonnet`. Never widen it to "any word": `hit your recursion/token/memory
limit` is a real code diagnostic and stays a negative fixture.

Contributed by `vk/723d-don-t-run-auto-f`, `vk/e0b5-auto-fix-persist`.

## Guards: reserve before I/O, fail closed

`ErrorRemediationGuard::try_reserve` makes its decision and claims the slot
atomically, before any remote call:

- **Recursion.** A source whose name starts with `Auto-fix: `, or that this
  process launched, never triggers. The name prefix is the *durable* guard
  that survives restarts. The in-memory set only covers renames.
- **Dedupe.** Each source workspace is remediated at most once per 24 h.
- **Cap.** At most `max_per_hour` launches in the trailing hour, and `0`
  launches nothing. A rate-limited attempt does *not* consume the source's
  dedupe slot.

Reserving a slot before I/O means a launch that fails half-way still counts,
and it is never retried. Recording only after success would let a
created-issue/failed-workspace sequence file duplicates. Dedupe and cap state
are in memory, so the worst case after a restart is `max_per_hour` extra
launches. Recursion is still blocked by the name prefix.

A configured pipeline that is missing or does not parse aborts the launch
before anything is created. Dropping it silently would run an unattended,
merging agent without, for example, its review stage (Codex round 1).

## Reuse the existing paths; call handlers directly

- **Issue.** `RemoteClient::create_issue`. The status is the first visible
  project status by `sort_order`, the same rule as MCP `default_status_id`.
- **Workspace.** Call `routes::workspaces::create::create_and_start_workspace`
  and `links::link_workspace` directly. Axum extractors (`State`, `Json`,
  `Extension`) are plain tuple structs. This inherits queueing, placement,
  attachment import and project-context composition
  ([[workspace-creation-reliability]]). The prompt is `title + description`,
  exactly as MCP `start_workspace` builds it from an issue. That means
  `is_speckit_pipeline(prompt)` provisions SpecKit automatically.
- **Pipeline block.** The Rust composer now lives in
  `api_types::pipeline_block` and is shared by MCP `create_issue` and the
  remediation consumer ([[task-pipeline-block]]).

## Gotcha: bundled pipelines differ from deployed ones

The live `~/.vibe-kanban/pipelines/*.toml` files are user-editable and have
drifted from `assets/pipelines/`:

- This deployment's SpecKit pipeline has a default-on `pr-and-merge` stage.
- The bundled SpecKit pipeline has only a default-off `merge` stage.

"Default stages" therefore do not reliably include a merge. An unattended fix
is only useful once it merges, so `remediation_stage_ids` adds the first
existing id from `merge_stage_ids` (default `["pr-and-merge", "merge"]`) when
no default stage already merges. When one does, the selection is exactly the
UI default and the block round-trips. A test that pinned the block
byte-for-byte to a real issue's block failed against the bundled assets.
Never test pipeline selection against deployed-pipeline text.

## Settings UI gotcha: `updateDraft` deep-merges arrays

`GeneralSettingsSection.updateDraft` uses lodash `merge`, which merges arrays
**by index**. `merge([a, b], [b])` yields `[b, b]`, not `[b]`, so deselecting a
repo can never shrink the list. The remediation card therefore replaces the
whole `auto_error_remediation` object through a dedicated setter. Use the same
approach for any array-valued config edited through that section.

## Reuse an active similar issue instead of filing a twin

Per-source dedupe cannot see across workspaces. When one root cause breaks
several workspaces, each would otherwise start its own merging agent. Before
filing, the consumer looks for an **active** remediation issue in the target
project whose recorded errors match. If it finds one, it comments the new
occurrence there and launches nothing.

- **Candidates.** Issues carrying the `<!-- vk:auto-remediation` marker, in
  a status the remote's own rule treats as active:
  `lower(name) NOT IN ('done','cancelled','canceled')`. Match on the marker,
  never on the copied `Auto-fix: …` title ([[issue-workspace-advisory]]).
- **Match.** Either an equal fingerprint (FNV-1a 64 over normalized text,
  stored in the marker) or a normalized word-set Jaccard similarity of at
  least 0.8. The text path also covers issues filed before fingerprints
  existed, by reading the error fence back out of the body. **No captured
  error never matches**, because two empty contexts are not evidence of the
  same cause.
- **Fail closed and serialize.** A lookup error launches nothing. "Search →
  create" runs under one async mutex, so two concurrent failures with the same
  cause cannot both miss and file twins. A failed comment is only logged: the
  occurrence belongs to the existing issue, so it is never a reason to
  launch.

## Gotchas from four rounds of Codex review

- **Offset pagination is not a snapshot.** If a candidate moves to Done
  between pages, later issues shift before the next offset and a match is
  skipped, so a duplicate launches. A fixed `limit` misses older matches. Read
  every candidate in **one** request with no limit, and fail closed if
  `issues.len() < total_count`.
- **Normalize every id form to one placeholder.** Separate `<n>` and
  `<hex>` placeholders, or length cut-offs that differ between decimal and
  hex, split one failure apart. `bad object 12345678` and `bad object
  a1b2c3d4` must fingerprint the same. So must `0xdeadbeef` and
  `0xdeadbee1`, and all-letter hashes like `deadbeef`. The order is:
  UUID, `0x` literal, decimal word, 8+ character hex word, then leftover digit
  runs as `<n>`. Almost no English word is 8+ letters of a–f.
- **Regex trap.** A lazy prefix followed by an optional capture group
  (`[^>]*?(?:fingerprint=(…))?[^>]*?-->`) succeeds *without* capturing,
  because skipping the optional group is tried first. Match the marker, then
  search its attributes in a second step.
- **Wire types.** `api_types::CreateIssueCommentRequest` was
  deserialize-only, because only the remote server consumed it. A local
  backend call needs `Serialize`. Add `skip_serializing_if` on the optional
  client id; ts-rs output is unchanged.

## Manual refresh investigations

The self-hosted command palette records a refresh incident before probing the VK health endpoint and reloading. The incident UUID doubles as the issue ID. SQLite reserves one workspace ID per incident so a lost response can be retried after navigation. The service checks the hourly launch limit when it queues the workspace, including on a retry of an old reservation.

Set `VK_FORCE_REFRESH_INVESTIGATIONS=1` on the coordinator to enable investigations. If setup fails, inspect the linked workspace for the error. When startup detects interrupted setup, it also attempts to post a recovery note on the original issue.

## Contributed by

- `vk/7e4f-auto-error-remed`
- `vk/3d1c-forced-refresh-t`
