# Tasks: PR monitor rate-limit (VAS-1351)

## Layer 0 — setup
- [x] T001 Run `pnpm install --frozen-lockfile` (worktree setup)

## Layer 1 — foundations (parallel)
- [x] T002 [P] Add `GitHostError::RateLimited`, `RateLimit`, `BatchOutcome` in `crates/git-host/src/types.rs`; export in `crates/git-host/src/lib.rs`
- [x] T003 [P] Pure policy module `crates/services/src/services/pr_poll.rs` (+ register in `crates/services/src/services/mod.rs`): `PollTier`, `tier_for`, `interval`, `due`, `RateBudget`, `AuthNegativeCache`, moved `last_workspace_activity`/idle constant, with unit tests
- [x] T004 [P] `PullRequest::get_open_with_activity` in `crates/db/src/models/pull_request.rs`

## Layer 2 — provider
- [x] T005 `crates/git-host/src/github/batch.rs`: GraphQL query builder, chunking (50), response parser, alias→URL mapping, tests (depends T002)
- [x] T006 Rate-limit classification + `batch_pr_status` in `crates/git-host/src/github/cli.rs`; provider `get_pr_statuses` in `crates/git-host/src/github/mod.rs`; serial default in `crates/git-host/src/lib.rs` (depends T005)

## Layer 3 — wiring
- [x] T007 [P] Credential fingerprint + negative-cache clear in `crates/services/src/services/github_credentials.rs` (depends T003)
- [x] T008 [P] `crates/server/src/routes/workspaces/workspace_summary.rs` reuse moved helper (depends T003)
- [x] T009 Rewrite `check_all_open_prs` in `crates/services/src/services/pr_monitor.rs`: tiered due set, negative cache, budget admit, batched lookups, stop-on-rate-limit, per-pass log (depends T003–T007)
- [x] T010 Discovery guard in `crates/services/src/services/pr_monitor.rs` / `pr_discovery.rs`: tiered intervals, budget, negative cache, abort on rate limit (depends T009)

## Layer 4 — docs & verification
- [x] T011 [P] `wiki/pr-monitor-rate-limit.md` + `wiki/INDEX.md` line
- [x] T012 `cargo test -p git-host -p services -p db -p server`, `pnpm run check`, `pnpm run lint`, `pnpm run format`
