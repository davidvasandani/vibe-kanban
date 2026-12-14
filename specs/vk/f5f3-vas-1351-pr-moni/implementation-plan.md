# Implementation plan: VAS-1351 PR monitor rate-limit

Order is dependency-first; each step compiles and has tests before the next.

1. **git-host types** (`crates/git-host/src/types.rs`)
   - `GitHostError::RateLimited { reset_at: Option<DateTime<Utc>>, message }`, `should_retry() == false`.
   - `RateLimit { limit, remaining, reset_at }`, `BatchOutcome`.
   - Trait method `get_pr_statuses(&self, &[String]) -> BatchOutcome` with serial default (Azure).
2. **gh CLI** (`crates/git-host/src/github/cli.rs`, new `batch.rs` for pure query build/parse)
   - `GhCliError::RateLimited` from `run()` stderr classification (`rate limit`, secondary limit).
   - `batch_pr_status(owner/host group, items)`: build GraphQL query (variables, aliases `p0..pN`,
     `rateLimit`), run `gh api graphql`, parse per alias, map to original URL.
   - Provider impl groups URLs by (host, owner), chunks 50, stops at first `RateLimited`.
   - Tests: chunking, alias mapping, null PR / NOT_FOUND, merged mapping, state parity, rate-limit text.
3. **services `pr_poll` module** (`crates/services/src/services/pr_poll.rs`, pure)
   - `PollTier`, `tier_for`, `interval`, `due`; move `last_workspace_activity` + idle constant here,
     re-use from `workspace_summary.rs`.
   - `RateBudget` (floor 20%, backoff, shared `Mutex`), `AuthNegativeCache` (fingerprint, 6h expiry,
     log-once). Unit tests for each.
4. **DB read** (`crates/db/src/models/pull_request.rs`): `get_open_with_activity` returning
   archived flag, workspace `updated_at`, latest coding-agent process status/completed_at.
   Runtime `query_as` to avoid touching `.sqlx`; if macros are used run `pnpm run prepare-db`.
5. **Credential identity + invalidation** (`github_credentials.rs`): expose a non-secret credential
   fingerprint per owner (row id + updated_at, or "ambient") and clear the negative cache in
   `invalidate_cache()`.
6. **Wire monitor** (`pr_monitor.rs`)
   - `check_all_open_prs`: select due PRs by tier, drop auth-cached owners, admit via budget,
     one batched call per credential group, apply `record_merge`/`update_status` per result,
     record auth failures, stop pass on `RateLimited`, update last-checked only for PRs actually answered.
   - Pass-level info log with counters.
   - Discovery: tiered `due_for_discovery` intervals, budget guard, negative cache, abort on rate limit;
     skip the extra `gh repo view` only if semantics stay identical (else document as follow-up).
7. **Docs/wiki**: new `wiki/pr-monitor-rate-limit.md` + INDEX line; note the archived-PR 6h decision.
8. **Verify**: `pnpm install --frozen-lockfile`, `cargo test -p git-host -p services -p db` (and server
   for the moved function), `pnpm run check`, `pnpm run lint`, `pnpm run format`,
   `pnpm run generate-types:check` if any `TS` type changes (none expected - internal types only).
9. **Review**: Codex review of the diff; fix confirmed findings.
10. **Ship**: PR against main, merge; knowledge page committed.

## Out of scope
Webhooks, remote crate, homelab deployment, Azure batching.

## Post-deploy checks (operator)
`grep -ci "rate limit"` on `vibe-kanban-dev` journal; `gh` spawn rate; merge detection <= 2 min on an
active workspace.
