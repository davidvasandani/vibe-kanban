# Contracts: Discover externally opened pull requests

Internal Rust interfaces only. No HTTP or wire change. The remote `PUT /v1/pull_requests` request body is unchanged.

## 1. Provider lookup (`crates/git-host`)

```rust
// GitHostProvider::list_prs_for_branch (signature unchanged)
async fn list_prs_for_branch(&self, repo_path: &Path, remote_url: &str, branch_name: &str)
    -> Result<Vec<PullRequestDetail>, GitHostError>;
```
- GitHub: `gh pr list --repo <base> --state all --head <branch> --limit 100 --json number,url,title,headRefName,baseRefName,state,mergedAt,mergeCommit,headRepository,headRepositoryOwner,createdAt`.
- `head_repo = headRepositoryOwner.login + "/" + headRepository.name`; `None` if either is null.
- Returns `Err` (not a short list) when the result count reaches the limit.
- Azure: unchanged behaviour, `head_repo = None`, `created_at = None`. Discovery runs only when `provider_kind()` is GitHub.

## 2. Selection (pure)

```rust
fn select_candidate(
    expected_head: &GitHubRepoRef,
    branch: &str,
    workspace_created_at: DateTime<Utc>,
    prs: Vec<PullRequestDetail>,
) -> Selection;
```
Rules, in order, each rejecting a PR:
1. `head_repo` is `None`, `head_branch` empty, or `created_at` is `None`.
2. `head_branch != branch` (exact).
3. `head_repo` differs from `expected_head` (ASCII case-insensitive).
4. `created_at < workspace_created_at`.

Then dedupe by `url`. 0 left → `None`. 1 → `Attach`. 2 or more → `Ambiguous(n)`; no preference by state, age or number.

## 3. Persistence (`crates/db`)

```rust
PullRequest::insert_discovered(conn: &mut SqliteConnection, workspace_id, repo_id,
    pr: &PullRequestDetail, target_branch: &str) -> Result<InsertOutcome, sqlx::Error>;
Workspace::record_archive_intent_in(conn: &mut SqliteConnection, workspace_id,
    trigger_key: &str, rule: &str, triggered_at: DateTime<Utc>) -> Result<(), sqlx::Error>;
// record_archive_intent(&SqlitePool, ..) delegates; behaviour unchanged.
```
- `insert_discovered`: `INSERT … ON CONFLICT(pr_url) DO NOTHING` with the provider's status, `merged_at`, `merge_commit_sha`. Then reads back by URL. Row owner mismatch → `OwnedElsewhere`.
- Both run inside the caller's single transaction per workspace.

## 4. Orchestration (`crates/services/src/services/pr_monitor.rs`)

```rust
// Called once per interval tick, before check_all_open_prs.
async fn discover_external_prs(&self) -> Result<(), PrMonitorError>;

// Testable without gh, container or network.
async fn apply_discoveries(pool: &SqlitePool, workspace: &Workspace, lookups: Vec<RepoLookup>)
    -> Result<DiscoveryOutcome, sqlx::Error>;
// DiscoveryOutcome { attached: Vec<Uuid /*repo_id*/>, archive_workspace: Option<MergedPr> }
```
Guarantees:
- A `Failed` lookup never aborts siblings and is never an error to the caller (logged with workspace, repo, credential owner).
- Merged PRs are attached only if no lookup of the workspace failed.
- One transaction per workspace (`apply_discoveries(pool, ws, items, held_before)`); a merge is recorded with `archive_hold`, and its intent is written only when the hold clears from `pending` (no open PR row, no confirmed open sibling, every repo known).
- The caller then runs the shared post-intent tail (`archive_workspace_automatically` + `pr_merged` analytics).

## 5. Remote sync (`crates/services/src/services/remote_sync.rs`)

```rust
pub enum SyncOutcome { Synced, NotApplicable, Retry, AuthRequired }
pub async fn try_sync_pr_to_remote(client: &RemoteClient, request: UpsertPullRequestRequest) -> SyncOutcome;
pub async fn sync_pr_to_remote(client: &RemoteClient, request: UpsertPullRequestRequest); // wrapper, unchanged signature
```
| Condition | Outcome |
|---|---|
| upsert 2xx | `Synced` |
| workspace not on remote (HEAD 404, or upsert 404) | `NotApplicable` |
| not authenticated | `AuthRequired`; not settled, the sweep stops, the row stays pending |
| workspace-exists check fails, upsert non-404 error, network error | `Retry` |

The sweep (`sync_pending_rows`) calls `mark_synced` for `Synced | NotApplicable` only. A row with `synced_at IS NULL` is sent with `try_sync_pr_to_remote` (PUT) first; a row with `synced_at` set is sent with PATCH and falls back to `try_sync_pr_to_remote` on 404. `PullRequest::update_status` leaves `synced_at` untouched.

## 6. Credentials
`github_credentials::resolve_for_repo(pool, git, repo_path)`, resolved per repo per pass. Not changed. Errors name the repo and owner and never include token material (wiki `github-owner-token-routing.md`).

## 7. Corrections round 2
- `Selection::Tracked(candidate)`: one match already recorded for the repo. `RepoLookup::{Unsupported, Tracked}` added; `apply_discoveries` refreshes a locally closed row to open or merged and reports `refreshed`.
- `pr_discovery::resolve_target(git, path, target_branch, workspace_branch) -> Resolution { Target | Unsupported | Indeterminate }`.
- Every repo of a workspace is looked up afresh each time (bounded concurrency); nothing is cached between ticks.

## Round 3
- Head repository = push destination (`pushRemote` > `pushDefault` > tracking > `origin`); `pushurl` or an unusable explicit remote skips the repo. Base lookup = target branch's own remote.
- Persisted `target_branch_name` = the PR's `baseRefName`.
- Scan results are reused only for an identical target; scans expire on no progress for one interval.
- A tracked merge is committed only after a fresh complete discovery of its workspace; otherwise it is retried next tick.
- Archive stays merge-triggered only: a sibling closing without merge never archives (unchanged rule).


## Round 4: durable merge hold
- The tracked poll never waits on a provider: `record_merge` writes status and `archive_hold` in one statement. The separate discovery loop retries every workspace with a hold each tick, and decides holds of workspaces it cannot look up (archived, no worktree) from recorded state.
- `RepoLookup::OpenSibling` (several candidates, one open) and an open PR owned by another workspace both confirm an open sibling: hold `open_sibling`, no archive now or after that PR closes unmerged. A failed lookup stays `Unknown` and never downgrades `open_sibling`.
- A merge beside a known open PR of the same workspace gets no hold and never archives; the existing sync order covers it. When the sibling later merges, its own decision archives.
- `open_sibling` is terminal: no lookups, no intent, and the merge stays out of remote sync (the remote would mark the issue Done and archive on it) even after the sibling closes unmerged. It holds only its own merge, so a later merge that passes its own decision reaches the remote. Only a linked open PR in the workspace releases it, without an intent. Known limit: such a merge is never registered on the remote as merged.
- Restart: holds and intents are rows. Crash before the decision keeps `pending`; crash after commit keeps the intent, which the monitor loop retries.
- The workspace link route skips the rows `PullRequest::held_merge_urls` returns (the sweep's predicate); the sweep sends them later.
- Holds are decided only by lookups started after the hold existed (`held_urls` before provider reads).
