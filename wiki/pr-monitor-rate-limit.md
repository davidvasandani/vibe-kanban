# PR monitor and the GitHub rate limit

The PR monitor (`services/pr_monitor.rs`) used to look up every open PR every 60s,
one `gh pr view` process each. With 125 open PRs that is ~7,500 GraphQL calls an
hour against a ~5,000/hour per-user allowance, which the server's `gh` login shares
with agents and user-facing PR routes. The monitor was throttled constantly, which
also broke user-facing PR actions (VAS-1351). The policy now lives in
`services/pr_poll.rs` (pure, unit tested) and the batching in
`git-host/src/github/batch.rs`.

## Rules

- **Tiering by workspace activity** (same "last activity" and 14-day idle cutoff as the
  workspace summary's `git status` skip; `last_workspace_activity` moved to `pr_poll`):
  Active (running or <=48h) 60s; Recent (<=14d) 10 min; Idle (>14d, or PR with no
  workspace) 1h; Archived 6h. Discovery: 5 min / 30 min / 2h.
- **Archived is not "never".** A human can merge a PR after its workspace is archived and
  the merge drives remote issue status, so archived PRs get a slow check (6h), not none.
- **Batching.** Due PRs are grouped by host+owner (one credential) and looked up with one
  aliased `repository(...){pullRequest(number:)}` GraphQL request per 50 PRs, plus
  `rateLimit { limit remaining resetAt }` in the same response (no extra call). Results
  map back by alias index to the **stored** `pr_url`, not the URL GitHub echoes.
- **Budget floor.** Below 20% remaining the monitor makes no calls until `resetAt`. A
  rate-limit refusal ends the whole pass, and every owner of the pass backs off (the
  server's ambient login is shared across owners without org tokens). Default back-off 5
  min when no reset time is known. Discovery shares the same `RateBudget`.
- **Auth negative cache.** A rejected credential is cached per owner, no-access/not-found
  per repo (a deleted repo must not block its owner). It is released when
  `github_credentials::invalidate_cache()` runs (every owner-token Settings write bumps
  `github_credentials::generation()`) or after 6h, and is logged once.

## Gotchas

- `gh api graphql` exits non-zero when the response has *any* `errors` entry, even with
  data for the other aliases. The batch path (`run_partial`) keeps stdout when it is a
  GraphQL document with `data`, so one inaccessible repo does not hide 49 good PRs.
- Rate-limit text must be classified **before** the 403/auth mapping: secondary limits
  come back as `HTTP 403`, which would otherwise look like `InsufficientPermissions` and
  poison the negative cache. `GitHostError::RateLimited` has `should_retry() == false`;
  the old `get_pr_status` backon loop retried rate-limit errors up to 3 times, multiplying
  calls exactly when throttled.
- A PR answered with an error is still marked checked, so a failing PR waits for its tier
  interval instead of being retried every tick. Schedule state is in memory; a restart
  re-checks everything once (3 batched requests for ~125 PRs).
- The held-merge workspaces in discovery stay due every tick (correctness), but are still
  subject to the budget and the negative cache.

## Review lessons

Codex review needed four rounds. Recurring themes worth checking up front for any
"poll less / back off" change: (1) a failure scoped too wide (one missing PR must not
poison a repo; an unreadable local token is not a GitHub rejection); (2) state that
suppresses work must have a release path (token change, expiry, "stay due" instead of
"stamp as checked"); (3) a policy meant for one provider leaking onto others (Azure,
Enterprise); (4) batch loops that must re-check the floor between chunks.

## Known limits (accepted, not fixed)

- The budget is keyed by credential *owner* (or one shared `ambient` key). Two owners
  configured with the **same** PAT count separately; fine-grained PATs are per-owner, so
  this needs a deliberate duplicate configuration.
- A workspace whose only repo was skipped by policy (rejected credential, spent
  allowance) is stamped as checked, so after the token is fixed it waits up to its
  discovery tier interval (2h when idle) unless it has a held merge. Tracked-PR status
  checks recover at once (rejected PRs stay due; only the cache suppresses them).
- Budget observations are published when a batch call returns, not between its chunks,
  so a concurrent discovery refusal is not seen mid-batch (at most 2-3 chunks). Any
  owner-token Settings write clears the whole budget (a replaced token is a fresh
  allowance); the first response relearns it.
- Pass logs count PRs answered, not provider requests.
- Archived PRs outside App coverage can lag up to 6h behind a human merge.

## Verify after a deploy

`journalctl -u vibe-kanban-dev | grep -ci "rate limit"` should stay ~0 over hours; the
`PR status pass finished` info line reports tracked/webhook/due/skipped/requested/remaining per pass;
an active uncovered PR is checked every 60 seconds under normal conditions.

## GitHub App notifications (VAS-1353)

The read-only receiver at POST /github/webhook authenticates raw bytes before
parsing. It keeps the last 512 PR delivery IDs and URLs in a shared local JSON
snapshot. Only the remote writes it, by atomic rename. The coordinator checks
it every two seconds, matches github.com owner, repository and number against
tracked unmerged rows, and verifies current state with the stored URL. Replays
cannot overwrite a recorded merge. An unrelated delivery skips the sync sweep.

The remote refreshes selected, active installations at boot, on installation
events and every ten minutes. Fresh coverage moves even archived rows to an
hourly safety pass and includes closed PRs to recover missed reopens. A failed
scan or an observation older than twenty minutes restores faster activity
tiers while retaining the last hourly safety set. A successful scan replaces
the set. Check the safety poll warning for changes discovered without hints.

Only a new matching hint invalidates a check stamp. Retain unresolved hints
through budget and credential blocks. Prune retries on scheduled passes only.
The optional SQLite base_only_version identifies a retarget with no workflow
transition. A hold release changes the row version and still reevaluates the
issue. A base-only PATCH uses /v1/pull_requests/base to avoid invoking an older
remote's status handler.

SQLite can advance a PR's updated_at beyond wall time when changes arrive
close together. A successful sync must acknowledge at least the version sent.
Use PullRequest::NEXT_VERSION for subsequent status changes, including
discovery, so an immediate close, reopen or merge still queues another send.

## Contributed by

- vk/f5f3-vas-1351-pr-moni
- vk/af5a-detect-pr-state (VAS-1353)
