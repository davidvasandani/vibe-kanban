# Implementation Plan: Discover externally opened pull requests

**Spec**: `./spec.md`
**Status**: Implemented through Phase 5 (stage 10). Phase 1 checks, T024/T025 credential/parity assertions and the T028 full regression are still open.

## Technical Context
- Rust workspace. Touched crates: `git-host` (provider lookup), `db` (SQLite models, `sqlx` macros, migrations), `services` (`pr_monitor.rs`, `remote_sync.rs`), `server` (generated TS types only).
- Storage: local SQLite `pull_requests` (`pr_url` is `UNIQUE`, migration `20260311000000_add_tracked_prs.sql`) and `workspace_archive_intents`. Remote Postgres is reached only through the existing `PUT /v1/pull_requests` upsert. No schema change is planned.
- Provider: GitHub only (`ProviderKind`). The `gh` CLI does the lookup, with credentials chosen per request by `services::github_credentials`.
- Loop: `PrMonitorService::start` ticks every 60 s (`pr_monitor.rs:80-181`). It polls open PR rows, syncs pending rows to remote, then retries pending archive intents.

## Corrections round 2 (supersede both the older text and the list above where they conflict)

1. **First sync registers through PUT.** A pending row with `synced_at IS NULL` is sent with the workspace-scoped `PUT /v1/pull_requests` (after the workspace-exists HEAD check), because PATCH succeeds against a URL already linked to another issue and would never link this workspace's issue. A row with `synced_at` set (a later status change) still uses PATCH, which updates every linked issue and keeps manual links; a PATCH 404 falls back to PUT as before. `PullRequest::update_status` no longer clears `synced_at` (pending is `synced_at < updated_at`), so NULL means "never registered". It is now dynamic SQL; its `.sqlx` entry was removed. No remote change. A failed PUT leaves `synced_at` NULL, so the retry is again a PUT.
2. **Tracked PRs refresh.** `select_candidate` returns `Tracked(candidate)` for a single match that is already recorded for the repo. `apply_discoveries` moves a row that is **closed locally** to the provider's `open` (reopened) or `merged` (reopened and merged between two ticks); merged needs the same sibling clean pass as an insert and records the one `pr:{url}` intent when no open PR remains. Rows in any other local state are left to `check_open_pr`. Repeating is a no-op, so the archive tail runs once.
3. **Unsupported is not unknown.** `RepoLookup::Unsupported` (no GitHub remote: local-only checkout, other provider; or provider `UnsupportedProvider`) does not block merged discovery. `RepoLookup::Unknown` (git unreadable, ambiguous remotes, shared identity, several matching PRs, failed or timed-out lookup) still does.
4. **Remote resolution from real git config** (`pr_discovery::resolve_target`). Uses `resolve_remote_for_branch` like `create_pr`; for a local branch that is the default remote (`remote.pushDefault`, else the first remote alphabetically), so base and head repo normally coincide and the head-repo check guards PRs from forks with the same branch name. If that remote is not github.com (a shared checkout or mirror whose `origin` is a local path), the single distinct GitHub remote is used instead; two or more distinct GitHub remotes are `Indeterminate`, never guessed. Resolution reads git config, so it runs once per tick inside `spawn_blocking`, and only when a workspace is due.
5. **Budget counts repositories.** `DISCOVERY_REPO_BUDGET` (8) bounds provider calls per tick across workspaces; `DISCOVERY_BATCH` still bounds how many workspaces start. A workspace with more repos keeps its answers in `ScanBook` and is decided only when every repo has one. A scan older than `DISCOVERY_INTERVAL` is dropped, so a decision never mixes observations from different cycles. Unfinished scans continue first on the next tick.

## Corrections from analysis (supersede conflicting text below)

1. **Internal discovery model, no TS churn.** `PullRequestDetail` is NOT changed. `git-host` gains `PrDiscoveryCandidate { pr, head_repo, created_at }` and `PrDiscovery { host, owner, repo, candidates }` (no `TS` derive) and a trait method `discover_prs_for_branch` (default `UnsupportedProvider`; only GitHub implements it). `list_prs_for_branch` is untouched. No `generate-types` run is needed.
2. **Exact identity.** A candidate attaches only if: lookup host is `github.com`; the PR URL parses (`parse_github_repo`) to the lookup repo; `head_repo` equals the push remote's `owner/name` (ASCII case-insensitive); head branch equals the workspace branch exactly. Identity is `(host, owner/repo lowercased, branch)`.
3. **Unique across candidate workspaces.** Before any lookup, resolve the identity of every eligible `(workspace, repo)`. Any identity shared by 2+ candidates (same workspace with duplicate repo registrations, or different workspaces with the same branch) is skipped with a warning and never looked up. A PR can then never attach to two workspaces.
4. **Tracked side PRs do not hide the workspace PR.** Eligibility no longer excludes repos that already have a `pull_requests` row (OQ-1 resolved differently). Candidates whose URL is already recorded for this `(workspace, repo)` are removed before counting (existing links are preserved and never rewritten); exactly one remaining candidate must exist to attach. A URL recorded for another workspace stays a candidate and yields `OwnedElsewhere` (nothing attached).
5. **Bounded cost without starvation.** In-memory per-`(workspace, repo)` last-checked map. A repo is due when never checked or last checked at least `DISCOVERY_INTERVAL` (5 min) ago. Each tick looks up at most `DISCOVERY_BATCH` (8) due repos, least recently checked first (never-checked first), so every repo is reached. Entries for repos no longer eligible are pruned. Pure function `due_for_discovery`, tested.
6. **Remote ordering for multi-repo workspaces.** In `sync_pending_to_remote`, pending open/closed rows are registered before merged rows. If any open/closed row of a workspace fails to sync (`Retry`), that workspace's merged rows are skipped this tick (stay pending), so the remote never sees a merge without its sibling PRs.
7. **Sync outcomes.** `SyncOutcome { Synced, NotApplicable, Retry }`. `NotApplicable` is only "workspace not on remote" (HEAD false or upsert 404). Auth failure and network/5xx failure are `Retry` (row stays pending; Auth also stops the sweep). This replaces the contract table row that mapped auth to `NotApplicable`.
8. **Remote issue rules unchanged.** Discovery sends the same `UpsertPullRequestRequest` as the tracked sweep and adds no remote logic.
9. **Eligibility.** Workspace not archived, has a worktree, repo has a github.com remote.

## What the code does today (inspection findings)

### Existing lookup and attach path
- `GitHostProvider::list_prs_for_branch` (`git-host/src/lib.rs:35`, GitHub impl `github/mod.rs:268`, CLI `github/cli.rs:354`) runs `gh pr list --state all --head <branch> --json number,url,title,headRefName,baseRefName,state,mergedAt,mergeCommit`.
  - `PullRequestDetail` (`git-host/src/types.rs:143`) carries no head repository and no creation time. `gh --head` matches the branch name only, so fork PRs with the same branch name are returned.
  - There is no `--limit`, so gh's default of 30 applies. A reused branch name with more than 30 PRs would be truncated silently.
- The only caller that attaches is the manual route `attach_existing_pr` (`server/src/routes/workspaces/pr.rs:540-700`). It takes `prs.into_iter().next()`, which is an implicit ranking that FR-5 forbids. It also sends `merged_at: None` in the remote upsert (`pr.rs` ~648). Discovery must not reuse that selection. That route is out of scope and stays unchanged.
- The monitor never looks up by branch. `check_all_open_prs` iterates `PullRequest::get_open` (`pr_monitor.rs:184`), so a PR that is never recorded, or one recorded and merged before the first poll, is never seen.

### Remote sync upsert and retry behaviour
1. `PullRequest::create` inserts with status `'open'` and `synced_at NULL`, and `update_status` resets `synced_at = NULL` (`db/models/pull_request.rs:26,102`). `get_pending_sync` selects `synced_at IS NULL OR synced_at < updated_at` (`:292`). Any new row is therefore swept by `sync_pending_to_remote` (`pr_monitor.rs:314`) on the same tick.
2. The sweep PATCHes first. On 404 it falls back to `sync_pr_to_remote` (`remote_sync.rs:187`), then calls `mark_synced` unconditionally (`pr_monitor.rs:365-368`). `sync_pr_to_remote` returns `()` and swallows every failure: workspace-exists check error, upsert 5xx, and network errors (`remote_sync.rs:161-212`).
   - **Defect that matters for discovery:** a transient failure on the first upsert of a discovered PR marks the row synced. It is never retried, and the issue never moves to review or Done on the remote. `Auth` is handled correctly at the PATCH step (the sweep stops, row stays pending).
   - The fix is local to the sweep. A new `try_sync_pr_to_remote` returns `Synced | NotApplicable | Retry`. `mark_synced` runs only for the first two. The existing `sync_pr_to_remote` stays as a thin wrapper, so the other callers (`pr.rs:465,652`, `links.rs:87`) keep their signature.
3. The remote handler `upsert_pull_request` (`remote/src/routes/pull_requests.rs`) runs in one Postgres transaction: find-or-create the PR by `(url, project)`, link it to the issue, `sync_status_from_pull_request`, then `get_txid`. A retried PUT is safe, and Principle V is already met. **No remote change is planned.** Discovery sends the same `UpsertPullRequestRequest` the tracked path sends, including the provider's `merged_at` (the sweep already does this at `pr_monitor.rs:356-364`).
4. Unverified, to confirm in T-R1: whether the `WorkMerged` signal path in `sync_status_from_workflow_signal` records a `workspace_archive_events` row. Only the terminal-status path in `remote/src/routes/issues.rs:241` is confirmed to do so. FR-11 only requires that discovery sends the identical request, so the answer shapes the test, not the design.

### Atomic archive intent
- Admission is `Workspace::try_archive_with_remote_intents` (`db/models/workspace.rs`, `BEGIN IMMEDIATE`). It needs an unacknowledged intent and no open PR row. Intents are `INSERT OR IGNORE` on `(workspace_id, trigger_key)`, keyed `pr:{url}` for PR merges, and the monitor loop retries every pending one (`pr_monitor.rs:100-179`). The intent row is therefore the durable hand-off.
- Tracked path (`check_open_pr` → `update_status` → `try_archive_workspace`) commits the status change and the intent as two separate autocommit writes. A crash between them leaves a `merged` row that `get_open` never revisits, so the intent is lost. This is a pre-existing gap and is out of scope (tracked-PR behaviour is unchanged per FR-11). Discovery must not inherit it. Recorded in `research.md` as a follow-up.
- `record_archive_intent` takes `&SqlitePool`. Discovery needs a connection-generic variant so the merged PR row and its intent commit in one SQLite transaction.

### Owner-routed credentials
- `check_open_pr` resolves credentials with `resolve_for_urls(pool, [pr.pr_url])` (`pr_monitor.rs:211`). Discovery has no PR URL yet. The established resolver for repository-level calls is `github_credentials::resolve_for_repo(pool, git, repo_path)` (`services/github_credentials.rs:74`). It covers every configured remote, which is what `attach_existing_pr` already does (`pr.rs:568`). Discovery calls it unchanged.
- Fail-closed behaviour comes with the call: a configured-but-unreadable owner entry makes the `gh` invocation fail with a credential error (wiki `github-owner-token-routing.md`, "Fail closed"). That is a per-repo discovery failure (FR-9), never a fallback to another identity.
- The monitor holds a `ContainerService`, which exposes `git()` (`container.rs:971`), so no new dependency is needed.

## Architecture & Approach

Order of work per monitor tick: `discover_external_prs()` → existing `check_all_open_prs()` → `sync_pending_to_remote()` → pending-archive retry. Discovery runs only on the interval tick, not on `sync_notify`.

### 1. Provider lookup returns identity (`git-host`)
- Add `head_repo: Option<String>` (`owner/name`) and `created_at: Option<DateTime<Utc>>` to `PullRequestDetail`. All existing constructors set `None`. Azure always returns `None`, which FR-4 then skips.
- In `GhCli::list_prs_for_branch` request `headRepository,headRepositoryOwner,createdAt` in addition to the current fields, and pass `--limit 100`. If the result length equals the limit, return an error (indeterminate). Treating a truncated list as complete could attach the only visible PR while a second exists (FR-5).
- A deleted fork yields a null `headRepository`, so `head_repo` is `None` and FR-4 skips the result.
- Regenerate TS with `pnpm run generate-types` (`generate_types.rs:319` exports `PullRequestDetail`). The new fields are optional, so consumers are unaffected.
- gh JSON field names are to be confirmed against the installed `gh` in T-G1 (not verified in this session).

### 2. Pure selection (`services/pr_monitor.rs`, or a sibling `pr_discovery.rs`)
`select_candidate(expected_head: &GitHubRepoRef, branch: &str, workspace_created_at, prs: Vec<PullRequestDetail>) -> Selection` where `Selection = Attach(PullRequestDetail) | None | Ambiguous(n)`.
- Reject when `head_repo` is `None`, `head_branch` is empty, or `head_branch != branch` (exact, case-sensitive: git refs are). Reject when `head_repo` does not equal the expected repo (case-insensitive: GitHub owners and names are). Reject when `created_at` is `None` or earlier than the workspace's `created_at` (FR-5a). Missing creation time is treated as missing identity: never attach on a guess.
- Deduplicate by URL, then attach only if exactly one remains in any state. Two or more yield `Ambiguous` with no ordering applied. There is no other age limit.
- Expected head repo is the **push remote of the workspace branch**: `git.resolve_remote_for_branch(repo_path, workspace.branch)`, the same call `create_pr` uses (`pr.rs:~339`), parsed with `utils::github_credentials::parse_github_repo`. The lookup is made against the target remote (`resolve_remote_for_branch(repo_path, target_branch)`, as `attach_existing_pr` does), because PRs live in the base repository. In the common case both are one repo. In a fork workflow they differ and the equality check is the fork guard. An unparseable remote means "no identity", so skip.
- Existing resolvers are reused, not re-derived (Principle XXI): `resolve_remote_for_branch`, `parse_github_repo`, `resolve_for_repo`.

### 3. Eligibility and per-workspace flow
Eligible repositories are `workspace_repos` rows of workspaces with `archived = FALSE` (see OQ-1 for the definition and the "no PR row yet" filter). Group by workspace, then:
1. **Phase 1 – look up every repo of the workspace.** Each repo yields `Found(prs)` or `Failed(err)`. A failure is logged with repo and workspace (and credential owner source per XLV) and does not stop siblings (FR-9). Environmental errors (`CliNotInstalled`, `NotAGitRepository`) log at `warn!`, as `PrMonitorError::is_environmental` does today.
2. **Phase 2 – decide, then commit once per workspace (FR-8).** For each `Found` repo run `select_candidate`.
   - `Attach` of an **open or closed** PR is recorded immediately.
   - `Attach` of a **merged** PR is recorded only if no repo of this workspace failed in phase 1. If any failed, it is left unattached and rediscovered next pass: a merged row implies its intent exists, and the unknown repo may hold an open PR that must block archive.
   - Rows to record and the archive intent are written in **one SQLite transaction** (below).
3. After commit, for each workspace that recorded a merged-PR intent, call `container.archive_workspace_automatically` and fire the `pr_merged` analytics event, the same two steps `try_archive_workspace` performs (`pr_monitor.rs:286-301`). `try_archive_workspace` is split into "record intent" and "post-commit archive + analytics", so both paths share the tail (Principle VI). If admission is deferred (pinned, running agent), the persisted intent is retried by the existing loop (FR-11).

### 4. Idempotent record + intent in one transaction (`db`)
- `PullRequest::insert_discovered(conn, workspace_id, repo_id, &PullRequestDetail, target_branch) -> Inserted(row) | Existing(row)`. It is one `INSERT … ON CONFLICT(pr_url) DO NOTHING` carrying the provider's real status, `merged_at` and `merge_commit_sha` (no `'open'`-then-update window), then a read-back by URL. If the existing row belongs to a different `(workspace_id, repo_id)`, return a distinct `OwnedElsewhere` result and attach nothing: unique ownership. `PullRequest::create`'s `COALESCE` would silently accept that.
- `Workspace::record_archive_intent_in(conn, …)`: the current body, generic over the connection. `record_archive_intent(&pool, …)` delegates to it, with no behaviour change.
- Transaction contents: all `insert_discovered` calls for the workspace, then, if any inserted row is `Merged` and `count_open` over the workspace (inside the same transaction, so it sees the new rows) is 0, `record_archive_intent_in(trigger_key = "pr:{url}", rule = "pr_merged", triggered_at = provider merged_at, else `Utc::now()` as `check_open_pr` does)`. Intent insert is `INSERT OR IGNORE`, so repeats are no-ops.
- Lifecycle runs only for `Inserted` rows. A repeated pass gets `Existing` or no candidate (the repo now has a row), so it produces no second row, intent, archive call or analytics event. If a sibling repo still has an open PR, no intent is written, matching the tracked path's "leave active" branch. When that PR later merges, `check_open_pr` records its own intent.
- Open and closed discovered rows enter `get_open` and the pending-sync sweep like any other row, so "tracked like an app-created PR" needs no extra code (FR-7). Closed never reaches the archive branch.

### 5. Remote sync retry fix (`services/remote_sync.rs`, `pr_monitor.rs`)
`try_sync_pr_to_remote(client, request) -> SyncOutcome` as in finding 2, and the sweep's 404 branch marks synced only on `Synced | NotApplicable` (workspace absent on remote, or not authenticated and the sweep stops). `Retry` leaves the row pending for the next tick. This also fixes the same silent loss for app-created PRs, which is an accepted side effect (one generalisation, not a fork).

## Data Model
See `./data-model.md`. No migration.

## Contracts
See `./contracts/discovery.md` (provider lookup, selection, DB and sync interfaces).

## Research Notes
See `./research.md` for decisions, alternatives rejected, and open items.

## Test Plan (maps to acceptance criteria)
Seams: `select_candidate` is pure. `apply_discoveries(pool, workspace, results)` takes already-fetched provider results, so it is tested against an in-memory migrated SQLite (`sqlx::migrate!("./migrations")`, the pattern in `db/models/worker_node.rs:198`) with no `gh`, container or network. Archive and analytics stay in the thin caller. Sync outcome is tested through a local TCP fake like `remote_sync::lifecycle_tests`.

| Acceptance criterion | Test |
|---|---|
| External PR attached, then tracked | `apply_discoveries` with one open PR → row `open`, `synced_at NULL`; present in `get_open` and `get_pending_sync` |
| Created and merged between passes | one merged PR → row `merged` with provider `merged_at`; one `pr_merged` intent; `try_archive_with_remote_intents` admits |
| Transient failure retried, no duplicates | repo `Failed` then `Found` on next call → one row; merged PR deferred while a sibling failed, attached next pass |
| Closed, unmerged | row `closed`, no intent, workspace not archived |
| Multiple matches, mixed states | every combination of open/merged/closed ×2 → no row, no intent; `select_candidate` returns `Ambiguous` |
| Stale PR / newer match | PR with `created_at` < workspace → rejected; stale + newer → newer attaches; no lookback beyond creation time (very old workspace + old-but-after PR attaches) |
| Different repo / branch / missing identity | fork same branch, other branch, `head_repo None`, `created_at None`, empty `head_branch` → skipped |
| Repeat produces one record, no repeated effects | run `apply_discoveries` twice → one row, one intent, second call reports no new lifecycle work; `OwnedElsewhere` row untouched |
| Multi-repo ordering (FR-8) | repo A merged, repo B has external open PR → no intent; repo A merged, repo B failed → merged deferred; both healthy and no open → intent |
| Owner credentials unchanged | no new credential code: assert discovery calls `resolve_for_repo` and the existing `github_credentials` tests still pass. Optionally a unit test that lookup input is `(repo_path, target remote URL)` |
| Sync retry | fake remote answers PATCH 404 then PUT 500 → row stays pending; next sweep PUT 200 → `mark_synced`. Auth → sweep stops, row pending |
| Existing suite | `cargo test --workspace`, `pnpm run check`, `pnpm run lint`, `pnpm run generate-types:check`, `pnpm run prepare-db` (new `query_as!` macros), `pnpm run format` |

Per the repo's memory of review practice, expect 3–4 independent review passes to converge on the git/credential-adjacent parts, with a direct unit test per fix.

## Constitution Check
Read against `.specify/memory/constitution.md` (the 65aa applicability note lists II, III, VI, XII, XLV).
- **II Test the contract.** The test plan above ties each acceptance criterion to a `#[cfg(test)]` test. ✔
- **III Small, reversible steps.** No schema change, no new service, no remote change. Discovery is one new step in the existing tick. ✔
- **V Remote mutations transactional.** Remote side untouched; the existing upsert already runs in one transaction with `txid`. The local analogue (row + intent in one SQLite transaction) follows the same spirit. ✔
- **VI Don't rebuild what shipped.** Reuses `list_prs_for_branch`, `resolve_for_repo`, `resolve_remote_for_branch`, `parse_github_repo`, `record_archive_intent`, the existing admission query, `archive_workspace_automatically`, and the pending-sync sweep. The sync-outcome change generalises `sync_pr_to_remote` rather than forking it. ✔
- **XII One authoritative owner for async hand-off.** The persisted `workspace_archive_intents` row is the claim boundary, and `try_archive_with_remote_intents` re-evaluates it under `BEGIN IMMEDIATE` at admission. The transaction does not span the provider calls, and no lock is held across `gh`. ✔
- **XXI One convention per concept; failures name what failed.** Remote and identity resolution reuse the existing resolvers. Discovery errors name the repo, workspace and credential owner. ✔
- **XLV Credentials follow the target resource.** Uses `resolve_for_repo` per call (fresh per request). A configured owner that cannot be read fails that repo's lookup and never falls through. Credentials are never logged. ✔
- **XXVIII Accepted lifecycle work outlives its request.** Archive after a discovered merge is driven by the durable intent and retried by the monitor loop. ✔
- **XXXV Entity identity.** A PR is attached only on a match of repo and branch identity, and an `OwnedElsewhere` row is never re-parented. ✔
- **LXI-style background work.** Discovery runs inside the monitor task, outside any request handler. Provider calls are the existing bounded `gh` calls with their retry/backoff. ✔ (cost note under Risks)

Deviations / open questions (none are blockers, none are silently resolved):
- **OQ-1 Eligibility.** The spec says "eligible for monitoring … including those with no PR recorded yet" but does not define eligibility. Proposed: workspace not archived (and worktree present), repo has a supported GitHub remote, and **no `pull_requests` row yet for that `(workspace, repo)`**. Rationale: a recorded PR already has lifecycle tracking, and this bounds `gh` calls to repos that still need discovery. If the intent is "every pass, every repo, including those with a recorded PR", the same code works by dropping the filter, at higher provider cost, and a recorded PR then counts as one of the candidates (deduped by URL). Needs a decision before implementation.
- **OQ-2 Merge timestamp fallback.** If the provider marks a PR merged but omits `mergedAt`, the tracked path uses `Utc::now()` (`pr_monitor.rs:226`). Discovery matches it for FR-11 parity, though `now` could out-rank an earlier explicit unarchive in the override check. Keep parity unless told otherwise.
- **OQ-3** (informational) The tracked path's two-write gap (see "Atomic archive intent") is left as-is per Out of Scope.

## Risks & Dependencies
- **Provider cost.** One `gh pr list` per eligible repo per 60 s tick. Eligibility filter (OQ-1) bounds it. If still too hot, add an in-memory per-repo next-check time (no schema) in a later change.
- **gh JSON fields.** `headRepository`, `headRepositoryOwner`, `createdAt` names and null-fork behaviour must be confirmed against the installed `gh` and covered by a parse test with real-shaped fixtures (T-G1).
- **Truncated lists** are treated as errors, never as complete, so large reused-branch histories retry rather than mis-attach.
- **Clock skew.** FR-5a compares provider `createdAt` to local `workspaces.created_at`. A PR created within seconds of the workspace on a skewed host could be rejected. The failure direction is "not attached", which the spec prefers over a wrong attach.
- **Sqlx offline data.** New `query_as!` macros require `pnpm run prepare-db` and committing the cache.
- **Dependencies.** None external. Sequencing: T-G (git-host) → T-D (db) → T-S (services) → tests → `generate-types`.
