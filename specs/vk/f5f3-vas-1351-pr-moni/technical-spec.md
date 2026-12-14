# Technical spec: PR monitor must not exhaust the GitHub rate limit (VAS-1351)

## Problem (verified in code)

`PrMonitorService::check_all_open_prs` (`crates/services/src/services/pr_monitor.rs`)
runs every 60s, loads every `pull_requests` row with `pr_status='open'`
(`PullRequest::get_open`) and calls `check_open_pr` one PR at a time:

1. `github_credentials::resolve_for_urls` (reads the owner-token table, may hit `op://`),
2. `GitHostService::get_pr_status` -> `GhCli::view_pr` -> one `gh pr view` subprocess
   (one GraphQL call) per PR. `get_pr_status` also wraps the call in a backon retry
   (3 retries, `should_retry()` is true for rate-limit text), so a throttled PR costs up
   to 4 calls.

`discover_external_prs` (second 60s loop) takes up to `DISCOVERY_BATCH=8` due workspaces
per tick (each due every `DISCOVERY_INTERVAL=5min`), and per repo runs `gh repo view`
(`get_repo_info`) plus `gh pr list`. Eligible workspaces are already non-archived only
(`pr_discovery::eligible_repos`), but are not tiered by activity.

Nothing reads the remaining budget, nothing stops a pass on "rate limit exceeded", and an
owner whose token is rejected is retried every pass.

## Goals / non-goals

Goal: cut GitHub usage >= 90% with no loss of promptness for active work; never exhaust
the per-user budget. Non-goals: webhooks (follow-up), changing remote sync, changing
`record_merge`/`update_status` semantics, non-GitHub providers (Azure keeps today's
per-PR path).

## Design

### 1. Tiering (pure, `pr_poll` module in `crates/services`)

`PollTier { Active, Idle, Archived }` and `poll_interval(tier)`:

| Tier | Definition | Interval |
|---|---|---|
| Active | workspace has a running execution, or last activity <= 48h ago | 60s (every tick) |
| Recent | last activity 48h..14d | 10 min |
| Idle | last activity > 14d (same idle cutoff as `workspace_summary::git_status_idle_after`) | 1 h |
| Archived | workspace archived | 6 h |
| Orphan | PR row without a workspace | 1 h (Idle) |

Archived PRs are **not** never-checked: a PR can still be merged by a human after the
workspace is archived, and `record_merge` drives remote issue status ("mark Done"). 6h
(4 checks/day) is the deliberate trade; documented in the wiki and constants doc.

Activity input: `last_workspace_activity(updated_at, latest_process, now)` currently lives
privately in `crates/server/src/routes/workspaces/workspace_summary.rs`. Move it (and the
14d constant) to `crates/services` so the monitor and the summary share one definition;
the server module re-imports it. A new DB read `PullRequest::get_open_with_activity`
returns each open PR with `workspace.archived`, `workspace.updated_at` and the latest
coding-agent process (status/completed_at) in one query - no N+1.

Per-PR schedule state is in memory (`HashMap<pr_url, Instant>` last-checked), rebuilt after
restart (first pass after restart checks everything once, in batches; cheap). A PR that
just changed state, or any PR when `sync_notify` fires, is not forced - keep it simple.
The 60s tick selects the due set: `due = now - last_checked >= interval(tier)`.

### 2. Batched GraphQL lookups (`git-host`)

New provider method (default impl falls back to the serial `get_pr_status`, so Azure is
unchanged):

```rust
async fn get_pr_statuses(&self, pr_urls: &[String]) -> BatchOutcome
```

`BatchOutcome { results: HashMap<String /*pr_url*/, Result<PullRequestDetail, GitHostError>>, rate_limit: Option<RateLimit>, stopped_by_rate_limit: bool }`.

GitHub impl (`GhCli::batch_pr_status`):
- Parse each URL with `parse_pr_reference`/`parse_github_repo` (owner, repo, number); group by
  credential owner (and host - enterprise hosts keep ambient creds, one group per host).
- Chunk each group to <= 50 PRs. One `gh api graphql -f query=...` per chunk, aliased
  `p0: repository(owner:$o0,name:$r0){ pullRequest(number:N){ number url state mergedAt mergeCommit{oid} title baseRefName headRefName } }`,
  plus `rateLimit { cost remaining resetAt }`. Variables are passed as `-F`/`-f` so no
  string interpolation of names into the query.
- Alias -> index map maps results back to `pr_url` (the original URL string as stored, not
  the response URL, so casing/`.git` variants cannot misroute). A null `pullRequest` or a
  repository `NOT_FOUND` error becomes a per-URL `RepoNotFoundOrNoAccess`. Partial GraphQL
  `errors` with `data` present are handled per alias, not by failing the batch.
- `state` OPEN/CLOSED/MERGED maps to `MergeStatus` exactly as `parse_pr_view` /
  `pr_response_to_detail` do today (reuse that mapping); `mergedAt` / `mergeCommit.oid`
  carried through so `record_merge` gets identical inputs.
- No backon retry on the batch: a rate-limit error must stop the pass, not be retried.
- 100 open PRs -> 2-3 requests, ~1 point each (GraphQL cost of 50 `pullRequest` lookups is 1).

Net: 125 PRs/min (~7,500 calls/h) -> tiers shrink the due set to ~active-only per minute
(7 young PRs) and batching turns that into 1 call; steady-state well under 100 calls/h,
> 98% reduction, plus ~34/41 fewer `gh` spawns.

### 3. Rate-limit awareness (`RateBudget`, pure + unit tested)

- Each GraphQL response yields `RateLimit { remaining, limit, reset_at }`. `limit` is
  requested via `rateLimit { limit cost remaining resetAt }`.
- Per-credential budget (keyed by owner token identity / "ambient"): `RateBudget::observe`.
  `RateBudget::admit(now, key) -> Admit::{Go, Wait(until)}`: below floor
  (`remaining < 20% of limit`, `limit` defaulting to 5000) => `Wait(reset_at + 1s jitter)`.
- `gh` error text containing `rate limit` (case-insens.: "API rate limit exceeded",
  "rate limit already exceeded", secondary "abuse"/"secondary rate limit") =>
  `GhCliError::RateLimited { retry_after }` -> `GitHostError::RateLimited { reset_at }`
  (new variant, `should_retry() == false`). Without a reset time, back off 5 min
  (secondary limits: 60s minimum per GitHub guidance, we use the same 5 min).
- Monitor behaviour: if the budget says Wait, skip the pass entirely (debug log once per
  backoff, not per tick). On `RateLimited` mid-pass, record the backoff and **stop the
  pass** - remaining chunks are not attempted. Discovery consults the same shared budget
  (single `Arc<RateBudget>` held by `PrMonitorService`), so the two loops cannot burn each
  other's allowance.
- User-facing PR routes are outside the monitor and unchanged, but the floor reserves
  >= 20% of the hourly allowance for them and agents.
- Unknown remaining (first pass, non-GraphQL discovery calls): admit; learn from the first
  response. Discovery `gh pr list` does not return headers; use `gh api rate_limit`? No -
  that is an extra call. Instead discovery shares the budget state fed by the batched
  status calls (every minute there is at least one status call while Active PRs exist),
  and discovery itself also converts rate-limit errors into backoff.

### 4. Auth negative cache (`AuthNegativeCache`, pure + unit tested)

- Key: `(host, owner_lowercase)`; value: `{ fingerprint, since, retry_after }`.
- Recorded when a lookup for that owner returns `AuthFailed`, `InsufficientPermissions` or
  `RepoNotFoundOrNoAccess` for **every** PR of the owner in the batch (a single repo
  NOT_FOUND may be a deleted repo, so repo-level failures key on `(owner, repo)` with the
  same rules; owner-level key only for `AuthFailed`/Bad credentials).
- `fingerprint` = a non-secret hash of the credential identity used (owner token row id +
  `updated_at`, or "ambient"). It changes when the owner token is updated/replaced, so the
  entry is dropped when settings change. `github_credentials::invalidate_cache()` (called
  on every settings create/update/delete) also clears the negative cache - the explicit
  "token changed" signal. Backstop: entries expire after 6h so a server-side permission
  fix is eventually seen.
- Skipped owners are logged once at `warn` when first cached ("suppressing lookups for
  owner X until token changes or 6h"), then `debug`. Skipped PRs keep status `open`
  (never marked closed on auth failure).

### 5. Discovery

`discover_external_prs` keeps its logic. Changes:
- Same tiering applied to `due_for_discovery` intervals: Active workspaces keep
  `DISCOVERY_INTERVAL` (5 min), Recent 30 min, Idle 2h (eligible repos are already
  non-archived). Held-merge workspaces stay due every tick (correctness path), but are
  still subject to budget Wait and negative cache.
- Budget guard before each workspace lookup chunk; auth negative cache keyed by repo owner
  from `resolve_for_repo`; `RateLimited` aborts the tick.
- `gh repo view` in `get_repo_info` is skipped when owner/repo parse from the remote URL
  (github.com) - one call instead of two per repo. (Included only if it can be done
  without changing `repo_identity` semantics; otherwise left as follow-up and noted.)

### 6. Observability

`info!` per pass: `due`, `skipped_tier`, `skipped_auth`, `requests`, `remaining`. Replaces
the unconditional "Checking N open PRs" line. These make the acceptance greps possible.

## Semantics preserved

For a due PR whose status is `Open` nothing is written (as today). Merged -> `record_merge`
with `merged_at.unwrap_or(now)` and `merge_commit_sha`; Closed -> `update_status`. Merge
detection for Active workspaces stays within one 60s tick + one batched request.

## Tests (required by acceptance)

- `pr_poll`: tier selection (running -> Active; 47h Active; 3d Recent; 15d Idle; archived;
  orphan), due selection given last-checked map, boundary cases.
- `git-host` batching: build query for mixed owners/repos > 50 (chunking), alias->URL
  mapping with a canned response (shuffled order, null PR, NOT_FOUND error, merged with
  mergeCommit), enterprise host grouping, state mapping parity with `parse_pr_view`.
- `RateBudget`: floor boundary (19.9% vs 20%), reset time passes -> Go, unknown -> Go,
  rate-limit error -> backoff then stop-pass behaviour (monitor-level test with a fake
  provider trait object or the pass planner function).
- `AuthNegativeCache`: record/skip, fingerprint change invalidates, invalidate_cache hook,
  6h expiry, log-once (returns `first_seen: bool`).
- Rate-limit error classification text fixtures (including the verbatim
  `GraphQL: API rate limit already exceeded for user ID 547876`).

## Rollout / acceptance after deploy to think2

Release via the normal VK deploy; verify `journalctl -u vibe-kanban-dev | grep -ci "rate limit"`
~0 over several hours, `gh` child spawns drop >= 90%, a merge on an Active workspace is
recorded in <= ~2 min. Hosting config is untouched (homelab repo not involved).

## Risks

- GraphQL partial errors for one inaccessible repo: handled per alias.
- Restart resets schedule: one full pass of ~125 PRs = 3 requests; fine.
- Archived 6h latency for a PR merged after archive: accepted, documented.
- Rate budget keyed per credential; server ambient user shared with agents' `gh` -
  floor protects them. We cannot see agents' use, only headroom reported by GitHub.
