# Tasks: Discover externally opened pull requests

**Plan**: `./plan.md`

Tasks are ordered by dependency. Tasks marked **[P]** touch independent files
and may run in parallel within their group. Each task names the file(s) it
changes.

**Scope decision (resolves OQ-1):** the initial discovery scope is active
GitHub workspace repos that lack a `pull_requests` row. "Active" means the
workspace is not archived and has a worktree. The repo needs a supported GitHub
remote. Repos that already have a row are not looked up.

## Phase 1: Verification of assumptions (before code that depends on them)
- [ ] T001 [P] (T-G1) Confirm the installed `gh pr list --json` field names `headRepository`, `headRepositoryOwner`, `createdAt` and the null-fork shape. Save real-shaped fixtures in `crates/git-host/src/services/github/testdata/pr_list_discovery.json`
- [ ] T002 [P] (T-R1) Check whether `sync_status_from_workflow_signal` (WorkMerged) writes `workspace_archive_events`. Record the answer in `specs/vk/65aa/research.md`
- [ ] T003 [P] (T-R2) Check that `PullRequestIssueRepository::create` is idempotent across repeated PUTs. Record the answer in `specs/vk/65aa/research.md`
- [ ] T004 [P] (T-D1) Confirm the `workspaces` / `workspace_repos` / `repos` columns for the eligibility query (`archived`, `worktree_deleted`, repo path). Record them in `specs/vk/65aa/data-model.md`

## Phase 2: Provider lookup (`git-host`)
- [ ] T005 Add `head_repo: Option<String>` and `created_at: Option<DateTime<Utc>>` to `PullRequestDetail`. Set `None` in every existing constructor, including Azure, in `crates/git-host/src/types.rs` and `crates/git-host/src/services/azure/` (depends on T001)
- [ ] T006 Extend `GhCli::list_prs_for_branch` in `crates/git-host/src/services/github/cli.rs`. Request the three new fields, pass `--limit 100`, and return an error when the result count reaches the limit. Map `head_repo` as `owner/name`, or `None` if either part is null (depends on T005)
- [ ] T007 Add parser tests in `crates/git-host/src/services/github/cli.rs` (`#[cfg(test)]`) using the T001 fixtures. Cover a normal fork, a deleted fork, and a truncated list that returns an error (depends on T006)
- [ ] T008 Regenerate the shared TS types in `shared/types.ts` with `pnpm run generate-types` (do not hand-edit). Source: `crates/server/src/bin/generate_types.rs` (depends on T005)

## Phase 3: Persistence (`db`)
- [ ] T009 [P] Add `Workspace::record_archive_intent_in(conn, …)` in `crates/db/src/models/workspace.rs`. Make `record_archive_intent(&pool, …)` delegate to it with no behaviour change
- [ ] T010 [P] Add `InsertOutcome` and `PullRequest::insert_discovered(conn, …)` in `crates/db/src/models/pull_request.rs`. Use `INSERT … ON CONFLICT(pr_url) DO NOTHING` with the provider's status, `merged_at` and `merge_commit_sha`. Read back by URL and return `OwnedElsewhere` on an owner mismatch
- [ ] T011 Add the eligibility query (active workspace, GitHub repo, no `pull_requests` row for `(workspace, repo)`) in `crates/db/src/models/workspace.rs` (depends on T004, T010)
- [ ] T012 Add `db` tests in `crates/db/src/models/pull_request.rs` and `crates/db/src/models/workspace.rs`. Use in-memory migrated SQLite. Cover a fresh insert, a repeat that returns `Existing`, `OwnedElsewhere` untouched, `record_archive_intent_in` idempotence, and the eligibility filter (depends on T009, T010, T011)
- [ ] T013 Run `pnpm run prepare-db` and commit the updated `crates/db/.sqlx/` cache (depends on T009, T010, T011)

## Phase 4: Remote sync retry fix (`services`)
- [ ] T014 [P] Add `SyncOutcome` and `try_sync_pr_to_remote` in `crates/services/src/services/remote_sync.rs`. Keep `sync_pr_to_remote` as a thin wrapper with an unchanged signature
- [ ] T015 Make the 404 branch of `sync_pending_to_remote` in `crates/services/src/services/pr_monitor.rs` call `mark_synced` only for `Synced | NotApplicable`. `Retry` leaves the row pending. Auth still stops the sweep (depends on T014)
- [ ] T016 Add sync-outcome tests in `crates/services/src/services/remote_sync.rs` using the local TCP fake from `lifecycle_tests`. Cover PATCH 404 then PUT 500 (row stays pending), a following PUT 200 (synced), workspace absent (`NotApplicable`) and auth (depends on T014, T015)

## Phase 5: Discovery logic (`services`)
- [ ] T017 Add `Selection` and the pure `select_candidate` in `crates/services/src/services/pr_discovery.rs` (new, registered in `crates/services/src/services/mod.rs`). Follow the contract's rule order (depends on T005)
- [ ] T018 [P] Add `select_candidate` tests in `crates/services/src/services/pr_discovery.rs`. Cover every mixed open/merged/closed pair as `Ambiguous`, stale PR rejected, stale plus newer attaches the newer one, a very old workspace with an old-but-after PR attaches, fork same branch, other branch, `head_repo None`, `created_at None`, empty `head_branch`, and a case-insensitive repo match (depends on T017)
- [ ] T019 Add `RepoLookup`, `DiscoveryOutcome` and `apply_discoveries(pool, workspace, lookups)` in `crates/services/src/services/pr_discovery.rs`. Behaviour:
  - Merged attaches are deferred if any lookup failed.
  - One SQLite transaction per workspace.
  - The intent is written only when a merged row was newly inserted and `count_open` is 0 (depends on T009, T010, T017)
- [ ] T020 Add `apply_discoveries` tests in `crates/services/src/services/pr_discovery.rs`. Cover:
  - open attach: row `open`, `synced_at NULL`, present in `get_open` and `get_pending_sync`
  - merged attach: provider `merged_at`, one `pr_merged` intent, admission passes
  - closed attach: no intent
  - two runs: one row, one intent, no new lifecycle work
  - failed then found: one row
  - FR-8 multi-repo ordering: merged plus sibling open writes no intent, merged plus failed sibling is deferred, all healthy writes the intent (depends on T019)
- [ ] T021 Split `try_archive_workspace` into "record intent" and a shared post-commit tail (`archive_workspace_automatically` + `pr_merged` analytics) in `crates/services/src/services/pr_monitor.rs`. The tracked path must behave exactly as before (depends on T009)
- [ ] T022 Implement `discover_external_prs` in `crates/services/src/services/pr_monitor.rs`:
  - Load eligible repos (T011) and group them by workspace.
  - Skip non-GitHub providers.
  - Resolve the expected head via `resolve_remote_for_branch` and `parse_github_repo`, and the lookup remote via the target branch.
  - Resolve credentials with `github_credentials::resolve_for_repo` per repo.
  - Call `list_prs_for_branch` and then `select_candidate`.
  - Log failures with repo, workspace and credential owner source, with no token material. Log environmental errors at `warn!`.
  - Pass the results to `apply_discoveries`, then run the shared tail (T021) (depends on T006, T011, T017, T019, T021)
- [ ] T023 Wire `discover_external_prs` into `PrMonitorService::start` in `crates/services/src/services/pr_monitor.rs`. It runs on the interval tick only, before `check_all_open_prs`, and not on `sync_notify` (depends on T022)

## Phase 6: Validation
- [ ] T024 Add a credential-routing test or assertion in `crates/services/src/services/pr_monitor.rs` that discovery lookups take `(repo_path, target remote URL)` and call `resolve_for_repo`. The existing `github_credentials` tests must keep passing (depends on T022)
- [ ] T025 FR-11 remote-sync parity check: assert that a discovered merged PR sends the same `UpsertPullRequestRequest` shape as the tracked sweep, including `merged_at`, in `crates/services/src/services/pr_monitor.rs` tests. Use the T002 answer to choose what the remote side asserts (depends on T002, T020, T015)
- [ ] T026 [P] Update documentation: add a short "external PR discovery" note to the PR monitoring docs, if one exists, under `docs/` (depends on T023)
- [ ] T027 Update the status of `specs/vk/65aa/plan.md` (resolve OQ-1 as the adopted scope) and move the "Follow-ups" in `specs/vk/65aa/research.md` into issues (depends on T023)
- [ ] T028 Run the full verification list: `pnpm install --frozen-lockfile`, `pnpm run generate-types:check`, `pnpm run prepare-db` (no diff), `cargo test --workspace`, `pnpm run check`, `pnpm run lint`, `pnpm run format` (depends on T008, T013, T016, T020, T023, T024, T025)
- [ ] T029 Run independent review passes on the git/credential-adjacent parts (`crates/services/src/services/pr_monitor.rs`, `crates/services/src/services/pr_discovery.rs`). Expect 3–4 passes, with a direct unit test per fix (depends on T028)

<!--
Conventions:
- `T001` … task ids are stable and referenced by the dependency graph.
- `[P]` … parallel-safe (independent files). Omit for tasks that must be serial.
- `[ ]` / `[x]` … completion checkbox, toggled from the workbench.
- `(T-G1)`, `(T-R1)`, `(T-R2)`, `(T-D1)` … the verification item ids from plan.md and research.md.
-->
