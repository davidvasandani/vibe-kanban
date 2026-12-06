# Data Model: Discover externally opened pull requests

No migration. All changes are in-memory types and queries over existing tables.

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
- `RepoLookup = Unknown | Unsupported | NoMatch | Attach(pr) | Tracked(pr)`
- `InsertOutcome = Inserted(PullRequest) | Existing(PullRequest) | OwnedElsewhere(PullRequest)`
- `SyncOutcome = Synced | NotApplicable | Retry | AuthRequired`

## State transitions for a discovered PR
```
(no row) --select_candidate=Attach--> row(status = provider state, synced_at NULL)
   open   -> existing poll (check_open_pr) -> merged/closed -> existing lifecycle
   merged -> same transaction records intent "pr:{url}" (if no open PR in workspace)
          -> archive_workspace_automatically (admission may defer; loop retries)
   closed -> no archive
row --first sweep (synced_at NULL)--> PUT ok => synced_at set ; PUT fails => stays pending, next try is PUT again
row --later change (synced_at set)--> PATCH ok | 404 -> PUT ok => synced_at set
closed row + provider open   -> row open (reopened), pending sync (PATCH)
closed row + provider merged -> row merged, one intent if no open PR remains (idempotent)
```

## Invariants
1. At most one `pull_requests` row per `pr_url`, owned by exactly one `(workspace_id, repo_id)`.
2. A discovered `merged` row exists only together with the intent evaluation for its workspace, taken in the same transaction and with every repo of the workspace discovered cleanly.
3. A row is never created from a candidate with missing repo, branch or creation identity.
4. Re-running discovery never changes an existing row, intent, or archive state, except that a locally closed tracked row follows its PR to open or merged once.
