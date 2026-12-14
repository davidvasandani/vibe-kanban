# Plan: PR monitor rate-limit (VAS-1351)

Source of truth for design detail: `technical-spec.md`; sequencing: `implementation-plan.md`;
interval values: `clarifications.md`.

## Files touched (all verified to exist)

| Area | File | Change |
|---|---|---|
| Types | `crates/git-host/src/types.rs` | `GitHostError::RateLimited`, `RateLimit`, `BatchOutcome` |
| Trait | `crates/git-host/src/lib.rs` | `get_pr_statuses` with serial default (Azure unchanged) |
| GitHub | `crates/git-host/src/github/cli.rs`, new `github/batch.rs`, `github/mod.rs` | GraphQL batch, rate-limit classification, no retry |
| Pure policy | new `crates/services/src/services/pr_poll.rs` (+ `services/mod.rs`) | tiers, `RateBudget`, `AuthNegativeCache` |
| DB | `crates/db/src/models/pull_request.rs` | `get_open_with_activity` (runtime `query_as`) |
| Creds | `crates/services/src/services/github_credentials.rs` | credential fingerprint; clear negative cache in `invalidate_cache` |
| Monitor | `crates/services/src/services/pr_monitor.rs` | tiered, batched, budget-guarded pass; discovery guard |
| Shared helper | `crates/server/src/routes/workspaces/workspace_summary.rs` | reuse moved `last_workspace_activity` / idle constant |
| Docs | `wiki/pr-monitor-rate-limit.md`, `wiki/INDEX.md` | knowledge |

## Constitution check
- Test the contract: unit tests for each required behaviour (spec SC-006).
- Small, reversible: no schema migration, in-memory schedule state, no new service.
- Don't rebuild: reuse `last_workspace_activity`, idle cutoff, `PullRequest::record_merge/update_status`,
  `parse_pr_view` state mapping, `invalidate_cache` signal, `due_for_discovery`.
- No frontend / remote crate change; shared TS types untouched (internal types, no `TS` derive).

## Research notes
GraphQL aliased `repository{pullRequest}` lookups cost ~1 point per request of <=50 nodes; `rateLimit`
field returns remaining/resetAt in the same response (no extra call). `gh api graphql` honours the same
per-owner token env as other `gh` calls via `GhCli::run` + `Target`. Existing `get_pr_status` retry
multiplies calls on throttle; batch path deliberately has none.

## Data model
In-memory only: `HashMap<pr_url, Instant>` last-checked; `RateBudget { per credential key: remaining, limit,
reset_at, backoff_until }`; `AuthNegativeCache { (host, owner[, repo]) -> {fingerprint, since, expires} }`.
No persisted changes.

## Risks
See `technical-spec.md` Risks. Open implementation choice: skipping `gh repo view` in discovery only if
identity semantics are preserved.
