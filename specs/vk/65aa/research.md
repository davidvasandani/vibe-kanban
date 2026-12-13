# Research: Discover externally opened pull requests

Companion to `./plan.md`. Sources are real files; nothing here was run against GitHub.

## Decisions

### D1. Extend `PullRequestDetail` instead of adding a second lookup
- **Decision:** add optional `head_repo` and `created_at` to `PullRequestDetail`, and request the extra fields in the existing `gh pr list` call.
- **Why:** one provider call per repo, one type, and Azure stays source-compatible (`None`). Principle III and VI.
- **Rejected:** a per-PR `get_pr_state` follow-up. `PrState` already has `head_repo`, but it costs one extra call per candidate per pass, and `PrState` has no creation time.
- **Rejected:** filtering with `--head owner:branch`. `gh pr list --head` does not accept the owner form, and server-side filtering would hide the very ambiguity FR-5 needs to see.

### D2. Treat truncation as failure
`gh pr list` defaults to 30 results. Counting candidates on a truncated list could report "exactly one" when two exist. Use `--limit 100` and an error when the limit is reached. The repo is retried next pass (FR-9).

### D3. Expected head repo is the push remote; lookup is in the base repo
`create_pr` resolves `push_remote` from the workspace branch and the target remote from the base branch (`server/src/routes/workspaces/pr.rs` ~339-350). PRs are listed in the base repository. Equality of `head_repo` with the push remote's repo is both the fork guard and the "exact repository match" of FR-3. Reusing `resolve_remote_for_branch` keeps the definition of "the workspace's repository" in one place.

### D4. No ranking anywhere
`attach_existing_pr` takes the first returned PR. Discovery counts candidates and refuses on two or more. The two paths now have different rules on purpose. The manual route is a user action and stays unchanged.

### D5. Row and intent commit together
Considered:
- **(a) Insert row, then call the existing `try_archive_workspace`.** Two autocommit writes. A crash between them strands a `merged` row with no intent, because `get_open` excludes merged rows. Same gap as the tracked path.
- **(b) Intent only, row later.** Loses "attached on the next pass".
- **(c) Chosen: one SQLite transaction** with all rows and the intent, using a connection-generic `record_archive_intent_in`. After commit, the monitor loop's existing retry covers any admission deferral.

### D6. Defer merged attaches while a sibling repo failed
FR-8 and FR-9 together: discovery of other repos continues after a failure, but archive must not be decided without the failed repo's data. Open and closed attaches can commit immediately, because neither can trigger archive. Merged attaches wait for a clean pass so that "merged row exists" always implies "its intent was evaluated with full information". Rejected: recording the intent anyway and relying on admission's open-PR check. The unknown repo has no row to block it.

### D7. Ownership check on insert
`PullRequest::create` uses `ON CONFLICT(pr_url) DO UPDATE SET workspace_id = COALESCE(existing, new)`. A URL already linked to another workspace would silently stay with the first owner and discovery would think it had attached. `insert_discovered` uses `DO NOTHING` and compares the owner, returning `OwnedElsewhere` so the caller logs it and skips.

### D8. Fix the sync mark-synced-on-failure bug generally
`sync_pr_to_remote` swallows errors and the sweep marks synced anyway (`pr_monitor.rs:365-368`). A discovered PR's first remote contact is exactly this path (PATCH 404 → PUT), so the retry requirement of the spec's acceptance criteria depends on it. The fix is in the shared path, not a discovery-only variant. The old function stays as a wrapper so fire-and-forget callers do not change.

### D9. Credentials: no new code
`resolve_for_repo` is already what the repo-level callers use, and the wiki states the table is re-read on each call and fails closed. FR-10 is satisfied by calling it. Not switching to `resolve_for_urls(remote_url)`: it covers only one URL and would drop the upstream/push owners a fork workflow needs.

## Alternatives not taken
- **New table or column for "discovered" provenance.** Not needed. A discovered row is indistinguishable from an app-created one, which is the requirement (FR-7).
- **Separate handler for merged/closed discovered PRs.** Forbidden by FR-7.
- **Server-side lookback window.** Forbidden by FR-5a.
- **Webhook-based discovery.** Out of the monitor's current polling model and not in scope.

## Follow-ups (not in this change)
- Tracked-path atomicity: `check_open_pr` should write the status change and intent in one transaction (D5 applied to `update_status` + `record_archive_intent`).
- `attach_existing_pr` sends `merged_at: None` in its remote upsert; the sweep corrects it only if the row is later marked pending again.
- Optional in-memory discovery backoff if provider cost is a problem.

## Items to verify during implementation
- **T-G1:** installed `gh pr list --json` field names (`headRepository`, `headRepositoryOwner`, `createdAt`) and the null-fork shape. Add a parser fixture.
- **T-R1:** whether `sync_status_from_workflow_signal` (WorkMerged) writes `workspace_archive_events`, so the FR-11 remote-sync test asserts the right thing.
- **T-R2:** that `PullRequestIssueRepository::create` is idempotent on repeated PUTs (the handler calls it on every upsert).
- **T-D1:** exact `workspaces`/`workspace_repos`/`repos` columns for the eligibility query (`archived`, `worktree_deleted`, repo path).
