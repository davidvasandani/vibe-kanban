# Data Model: Discover externally opened pull requests

One migration (`20261206000000_pr_archive_hold.sql`): `pull_requests.archive_hold`. Other changes are in-memory types and queries over existing tables.

## Archive hold (durable)
`pull_requests.archive_hold TEXT NULL CHECK IN ('pending','open_sibling')`, written in the same statement that records a merge. It replaces the former in-memory `deferred_archives` map.
- `NULL`: settled. Sent to the remote in the normal sweep order.
- `pending`: the merge waits for a complete discovery of its workspace. Not sent to the remote; may still trigger archival.
- `open_sibling`: an open PR for the branch was confirmed but is not linked to this workspace (owned by another workspace, or several candidates). Terminal: never sent to the remote and never triggers archival, even if that PR later closes unmerged; only a linked open PR in the workspace releases it (without an intent).

Writers: `PullRequest::record_merge` (tracked poll: `NULL` if another row of the workspace is open, else `pending`), and discovery (`insert_discovered`, `refresh_closed`: `pending` for a merge). Decisions are made only by `apply_discoveries` (one `BEGIN IMMEDIATE` transaction, with the archive intent) for merges in the `held_urls` snapshot taken before the provider reads, plus merges it recorded itself.

Sync eligibility is part of the `get_pending_sync` statement: a merged row is excluded when it has a hold itself or while any merged row of its workspace is `pending` (an `open_sibling` hold excludes only its own merge), so hold and row snapshot cannot disagree. Holds do not touch `updated_at`, so `mark_synced_by_url(read_at)` is unaffected.

## Existing tables used
- `pull_requests` (`crates/db/migrations/20260311000000_add_tracked_prs.sql`): `id`, `workspace_id`, `repo_id`, `pr_url UNIQUE`, `pr_number`, `pr_status` (`open|merged|closed|unknown`), `target_branch_name`, `merged_at`, `merge_commit_sha`, `created_at`, `updated_at`, `synced_at`. A discovered row looks like an app-created one. `synced_at` is `NULL` on insert, so the pending-sync sweep picks it up.
- `workspace_archive_intents` (`workspace_id`, `trigger_key`, `rule`, `triggered_at`, `acknowledged`, `archived_at`): discovery writes `trigger_key = "pr:{pr_url}"`, `rule = "pr_merged"`, as the tracked path does. Unique on `(workspace_id, trigger_key)` via `INSERT OR IGNORE`.
- `workspaces` (`archived`, `created_at`, `branch`), `workspace_repos` (`workspace_id`, `repo_id`, `target_branch`), `repos` (path): read for eligibility and for the FR-5a creation-time bound.

## Changed Rust types
`git_host::PullRequestDetail` (exported via `generate_types.rs:319`):

| Field | Type | Meaning |
|---|---|---|
| `head_repo` (new) | `Option<String>` | `owner/name` of the repository holding the head branch. `None` for a deleted fork, or a provider that does not report it. |
| `created_at` (new) | `Option<DateTime<Utc>>` | Provider creation time. `None` is treated as missing identity. |

## New in-memory types (services)
- `RepoLookup { repo_id, target_branch, expected_head: GitHubRepoRef, result: Result<Vec<PullRequestDetail>, GitHostError> }`
- `Selection = Attach | Tracked | None | Ambiguous(usize)`
- `RepoLookup = Unknown | OpenSibling | Unsupported | NoMatch | Attach(pr) | Tracked(pr)` (`OpenSibling`: confirmed open, not attachable; distinct from a failed lookup)
- `InsertOutcome = Inserted(PullRequest) | Existing(PullRequest) | OwnedElsewhere(PullRequest)`
- `SyncOutcome = Synced | NotApplicable | Retry | AuthRequired`

## State transitions for a discovered PR
```
(no row) --select_candidate=Attach--> row(status = provider state, synced_at NULL)
   open   -> existing poll (check_open_pr) -> merged/closed -> existing lifecycle
   merged -> recorded with hold `pending`; the same transaction that decides it records intent "pr:{url}" (no open PR, every repo known, no confirmed open sibling)
          -> archive_workspace_automatically (admission may defer; loop retries)
   closed -> no archive
row --first sweep (synced_at NULL)--> PUT ok => synced_at set ; PUT fails => stays pending, next try is PUT again
row --later change (synced_at set)--> PATCH ok | 404 -> PUT ok => synced_at set
closed row + provider open   -> row open (reopened), pending sync (PATCH)
closed row + provider merged -> row merged, one intent if no open PR remains (idempotent)
```

## Invariants
1. At most one `pull_requests` row per `pr_url`, owned by exactly one `(workspace_id, repo_id)`.
2. A merged row's archive intent is written only in the transaction that clears its `pending` hold, with every repo of the workspace looked up cleanly and none open. Holds survive restarts; an unknown lookup only keeps the hold and is retried each tick.
3. A row is never created from a candidate with missing repo, branch or creation identity.
4. Re-running discovery never changes an existing row, intent, or archive state, except that a locally closed tracked row follows its PR to open or merged once.
