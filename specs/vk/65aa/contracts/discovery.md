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
- One transaction per workspace; `archive_workspace` is `Some` only when a merged row was newly inserted and the workspace has no open PR row.
- The caller then runs the shared post-intent tail (`archive_workspace_automatically` + `pr_merged` analytics).

## 5. Remote sync (`crates/services/src/services/remote_sync.rs`)

```rust
pub enum SyncOutcome { Synced, NotApplicable, Retry }
pub async fn try_sync_pr_to_remote(client: &RemoteClient, request: UpsertPullRequestRequest) -> SyncOutcome;
pub async fn sync_pr_to_remote(client: &RemoteClient, request: UpsertPullRequestRequest); // wrapper, unchanged signature
```
| Condition | Outcome |
|---|---|
| upsert 2xx | `Synced` |
| workspace not on remote (HEAD 404, or upsert 404) | `NotApplicable` |
| not authenticated | `NotApplicable`; the sweep also stops, as today |
| workspace-exists check fails, upsert non-404 error, network error | `Retry` |

The sweep (`sync_pending_to_remote`, 404 branch) calls `mark_synced` for `Synced | NotApplicable` only.

## 6. Credentials
`github_credentials::resolve_for_repo(pool, git, repo_path)`, resolved per repo per pass. Not changed. Errors name the repo and owner and never include token material (wiki `github-owner-token-routing.md`).
