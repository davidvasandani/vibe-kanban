# Tasks: Discover externally opened pull requests

**Plan**: `./plan.md` (see its "Corrections from analysis" section, which supersedes older text)

Tasks are ordered by dependency. **[P]** tasks touch independent files.
Annotations: **DONE** code landed, **UNVERIFIED** written but not yet compiled/run, **REPLACED** superseded by a correction, **DROPPED** unnecessary.

## Phase 1: Verification of assumptions
- [ ] T001 [P] Confirm `gh pr list --json` field names `headRepository{name}`, `headRepositoryOwner{login}`, `createdAt` against the installed gh. **PARTIAL**: parser tests use inline fixtures in the documented gh shape; running `gh pr list --json` needs approval and was not done.
- [ ] T002 [P] Check whether `sync_status_from_workflow_signal` (WorkMerged) writes `workspace_archive_events`; record in `research.md`.
- [ ] T003 [P] Check `PullRequestIssueRepository::create` is idempotent across repeated PUTs; record in `research.md`.
- [ ] T004 [P] Confirm `workspaces` / `workspace_repos` / `repos` columns for the eligibility query; record in `data-model.md`.

## Phase 2: Provider lookup (`git-host`)
- [x] T005 **REPLACED**: do not add fields to `PullRequestDetail`. Added internal `PrDiscoveryCandidate` / `PrDiscovery` in `crates/git-host/src/types.rs` (no TS derive).
- [x] T006 **REPLACED**: `list_prs_for_branch` untouched. Added `GhCli::discover_prs_for_branch` (`--limit 100`, error at the limit, `owner/name` head repo) and trait method `discover_prs_for_branch` (default `UnsupportedProvider`, GitHub impl with retry). **UNVERIFIED** (not compiled).
- [x] T007 Parser tests in `crates/git-host/src/github/cli.rs`: normal fork, deleted fork/missing time, truncated list. **UNVERIFIED** (not run).
- [ ] T008 **DROPPED**: no public type changed, so no `generate-types` change. Still run `generate-types:check` in T028.

## Phase 3: Persistence (`db`)
- [ ] T009 [P] `Workspace::record_archive_intent_in(conn, …)`; `record_archive_intent` delegates.
- [ ] T010 [P] `InsertOutcome` and `PullRequest::insert_discovered(conn, …)` (`ON CONFLICT(pr_url) DO NOTHING`, owner check → `OwnedElsewhere`).
- [ ] T011 Eligibility query (active workspace with worktree, repo, **no filter on existing `pull_requests` rows**) (depends on T004).
- [ ] T012 `db` tests: fresh insert, repeat → `Existing`, `OwnedElsewhere` untouched, intent idempotence, eligibility including a repo with a tracked side PR.
- [ ] T013 `pnpm run prepare-db`; commit `.sqlx` cache.

## Phase 4: Remote sync (`services`)
- [ ] T014 [P] `SyncOutcome` + `try_sync_pr_to_remote` in `remote_sync.rs` (`NotApplicable` only for workspace-absent; auth and other errors → `Retry`). `sync_pr_to_remote` stays a wrapper.
- [ ] T015 404 branch of `sync_pending_to_remote` marks synced only for `Synced | NotApplicable`; auth stops the sweep, row stays pending.
- [ ] T015a Sweep ordering: sync pending open/closed rows before merged; a `Retry` for a workspace's non-merged row defers that workspace's merged rows this tick (depends on T015).
- [ ] T016 Tests with the local TCP fake: PATCH 404 → PUT 500 stays pending; auth stays pending; workspace absent marks synced; ordering/deferral.

## Phase 5: Discovery logic (`services`)
- [ ] T017 `pr_discovery.rs` (new): `Selection`, pure `select_candidate` (identity rules, already-tracked URLs removed, FR-5a, dedupe, exactly one).
- [ ] T017a [P] Pure `unique_identities` (skip identities shared by 2+ candidates) and `due_for_discovery` (interval + batch, LRU, no starvation).
- [ ] T018 [P] Tests for T017/T017a: all mixed-state pairs ambiguous, stale/reused head, tracked side PR does not hide the workspace PR, fork/other branch/None identity, case-insensitive repo, duplicate registrations, cross-workspace duplicate, batch rotation reaches all repos.
- [ ] T019 `apply_discoveries` (one SQLite transaction per workspace; merged deferred if any sibling lookup failed or any sibling open/closed attach is not yet recorded; intent only when merged newly inserted and `count_open == 0`).
- [ ] T020 `apply_discoveries` tests (open, merged, closed, repeat, failed-then-found, FR-8 ordering).
- [ ] T021 Split `try_archive_workspace` into intent + shared tail (behaviour unchanged for the tracked path).
- [ ] T022 `discover_external_prs` in `pr_monitor.rs`: eligible → identities → unique → due batch → `resolve_for_repo` + `discover_prs_for_branch` → select → apply → shared tail. Log failures without token material.
- [ ] T023 Wire into `start()` on the interval tick only, before `check_all_open_prs`.

## Phase 6: Validation
- [ ] T024 Credential-routing assertion (lookup uses `(repo_path, target remote URL)` and `resolve_for_repo`).
- [ ] T025 Remote parity: discovered merged PR yields the same `UpsertPullRequestRequest` shape (uses T002).
- [ ] T026 [P] Docs note if a PR-monitoring doc exists.
- [ ] T027 Update plan status; record follow-ups in `research.md` only (**no external issues**).
- [ ] T028 Regression: `pnpm install --frozen-lockfile`, `generate-types:check`, `prepare-db` no diff, `cargo test --workspace`, `pnpm run check`, `pnpm run lint`, `pnpm run format`.
- [ ] T029 **DEFERRED by instruction**: no review, wiki or PR in this pass.

Staging: stage only the Phase-10 files when done; no commit/PR.
