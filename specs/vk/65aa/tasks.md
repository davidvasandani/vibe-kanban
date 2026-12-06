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
- [x] T009 [P] `Workspace::record_archive_intent_in(conn, …)`; `record_archive_intent` delegates.
- [x] T010 [P] `InsertOutcome` and `PullRequest::insert_discovered(conn, …)` (`ON CONFLICT(pr_url) DO NOTHING`, owner check → `OwnedElsewhere`).
- [x] T011 Eligibility query (active workspace with worktree, repo, **no filter on existing `pull_requests` rows**) (depends on T004).
- [x] T012 `db` tests: fresh insert, repeat → `Existing`, `OwnedElsewhere` untouched, intent idempotence, eligibility including a repo with a tracked side PR. **DONE, passing** (7 tests in `crates/db/src/models/pr_discovery.rs`; module `db::models::pr_discovery` holds `apply_discoveries`, `insert_discovered`, `eligible_repos`).
- [ ] T013 `pnpm run prepare-db`; commit `.sqlx` cache. **N/A**: all new SQL is dynamic `sqlx::query`/`query_as`, so no `.sqlx` change; confirm with `prepare-db` in T028.

## Phase 4: Remote sync (`services`)
- [x] T014 [P] `SyncOutcome` + `try_sync_pr_to_remote` in `remote_sync.rs` (`NotApplicable` only for workspace-absent; auth and other errors → `Retry`). `sync_pr_to_remote` stays a wrapper.
- [x] T015 404 branch of `sync_pending_to_remote` marks synced only for `Synced | NotApplicable`; auth stops the sweep, row stays pending.
- [x] T015a Sweep ordering: sync pending open/closed rows before merged; a `Retry` for a workspace's non-merged row defers that workspace's merged rows this tick (depends on T015).
- [x] T016 Tests with the local TCP fake: PATCH 404 → PUT 500 stays pending; auth stays pending; workspace absent marks synced; ordering/deferral. **DONE, passing** (4 sweep tests in `pr_monitor.rs`; auth-stops-sweep path is not covered by a test).

## Phase 5: Discovery logic (`services`)
- [x] T017 `pr_discovery.rs` (new): `Selection`, pure `select_candidate` (identity rules, already-tracked URLs removed, FR-5a, dedupe, exactly one).
- [x] T017a [P] Pure `unique_identities` (skip identities shared by 2+ candidates) and `due_for_discovery` (interval + batch, LRU, no starvation). **Keyed per workspace** (not per repo) so all repos of a workspace are looked up together, which FR-8 needs for merged deferral.
- [x] T018 [P] Tests for T017/T017a: all mixed-state pairs ambiguous, stale/reused head, tracked side PR does not hide the workspace PR, fork/other branch/None identity, case-insensitive repo, duplicate registrations, cross-workspace duplicate, batch rotation reaches all repos. **DONE, passing** (9 tests in `pr_discovery.rs`).
- [x] T019 `apply_discoveries` (one SQLite transaction per workspace; merged deferred if any sibling lookup failed or any sibling open/closed attach is not yet recorded; intent only when merged newly inserted and `count_open == 0`). **Landed in `db::models::pr_discovery`** (not services), so it is tested against a migrated in-memory SQLite.
- [x] T020 `apply_discoveries` tests (open, merged, closed, repeat, failed-then-found, FR-8 ordering).
- [x] T021 Split `try_archive_workspace` into intent + shared tail (behaviour unchanged for the tracked path).
- [x] T022 `discover_external_prs` in `pr_monitor.rs`: eligible → identities → unique → due batch → `resolve_for_repo` + `discover_prs_for_branch` → select → apply → shared tail. Log failures without token material. **UNVERIFIED end to end**: compiles and its parts are tested, but no test drives the monitor with a real `gh`/git.
- [x] T023 Wire into `start()` on the interval tick only, before `check_all_open_prs`.

## Phase 6: Validation
- [ ] T024 Credential-routing assertion (lookup uses `(repo_path, target remote URL)` and `resolve_for_repo`).
- [ ] T025 Remote parity: discovered merged PR yields the same `UpsertPullRequestRequest` shape (uses T002).
- [ ] T026 [P] Docs note if a PR-monitoring doc exists.
- [ ] T027 Update plan status; record follow-ups in `research.md` only (**no external issues**).
- [ ] T028 Regression: `pnpm install --frozen-lockfile`, `generate-types:check`, `prepare-db` no diff, `cargo test --workspace`, `pnpm run check`, `pnpm run lint`, `pnpm run format`.
- [ ] T029 **DEFERRED by instruction**: no review, wiki or PR in this pass.

## Phase 7: Corrections round 2 (Codex review 1)
- [x] T030 First sync via workspace-scoped PUT; later updates PATCH; `update_status` keeps `synced_at`. Tests: `first_sync_registers_with_the_workspace_scoped_put`, `first_sync_failure_stays_first_sync_until_put_succeeds`, `later_update_uses_patch_to_keep_manual_links`, `later_update_falls_back_to_put_when_remote_lost_the_row`, db `status_update_keeps_registration_marker_but_stays_pending`.
- [x] T031 Reopen and close-then-merge: `Selection::Tracked`, `RepoLookup::Tracked`, `refresh_closed`. Tests in `db::models::pr_discovery`.
- [x] T032 `Unsupported` vs `Unknown`. Test `unsupported_sibling_does_not_block_merged_but_unknown_does`; resolver tests with real `git init` checkouts (GitHub origin in three URL forms, `pushDefault`, shared checkout with local-path origin, local-only, other provider, ambiguous, unreadable).
- [x] T033 Repo budget and `ScanBook`; resolution in `spawn_blocking`. `scan_book_carries_results_and_expires_old_scans`. The tick orchestration itself (`discover_workspace`) is not driven end to end by a test (needs `gh`).
- [x] T034 Duplicate archive tail removed (621287f4).
## Phase 8: Corrections round 3 (Codex review 2)
- [x] T035 Head repository from the push destination, separate from the base lookup: `branch.<b>.pushRemote` > `remote.pushDefault` > `branch.<b>.remote` > `origin`/only remote. A `remote.<name>.pushurl`, a missing remote, or an explicit remote that is not GitHub is ambiguous and skips the repo (`Indeterminate`). The base lookup now follows the target branch's own remote (never `pushDefault`). Tests in `pr_discovery.rs`: `branch_push_remote_beats_push_default_and_tracking`, `push_url_or_unusable_explicit_remote_is_ambiguous`, `push_default_picks_the_remote_like_pr_creation_does`.
- [x] T036 The PR's own base branch is persisted (`DiscoveredPr.base_branch`; `RepoDiscovery.target_branch` removed). Test `discovered_pr_keeps_its_own_base_branch`.
- [x] T037 `ScanBook` entries carry the `ResolvedTarget` they were made for and are reused only while the repo still resolves to the same, uniquely owned target; non-target outcomes are recomputed every tick. A scan expires after one interval **without progress** (not from its start), so a workspace with many repos finishes. Tests `scan_book_reuses_a_result_only_for_the_same_target`, `scan_expires_on_missing_progress_not_on_age`. One path now: `discover_workspace` serves both the tick and the merge gate.
- [x] T038 (superseded by T039) merge gate deferred the row; now only the archive decision is deferred.
- [x] T039 **Not changed, on purpose**: a sibling PR closing without a merge has never been an archive trigger, and the requested P2 would change that user-required rule. Archive-on-merge only. Regression test `sibling_closing_without_merge_is_never_an_archive_trigger`.
- Still open: T001-T003 (confirm `gh` fields and WorkMerged archive behaviour), T024-T029; external issues, PR and wiki are deferred by instruction.

Staging: commit only to the task branch; no PR.
- [x] T039 Stage 11 simplification: `ScanBook` and the repo budget are gone; discovery looks up all repos of a due workspace afresh with `DISCOVERY_CONCURRENCY` and runs on its own interval. Tracked status is always recorded; the archive decision runs a fresh complete discovery and, if incomplete, is retried each poll from an in-memory map (restart leaves the workspace active). Ambiguity is split: all-closed/merged candidates are history (`NoMatch`), an open candidate is a real sibling (`Unknown`, blocks archive). Identity now includes the head repo; remote-tracking targets resolve through `GitService::get_remote_from_branch_name`; app-side registration marks `synced_at`; `gh` listing limit raised to 1000 (gh pages internally) with truncation still an error.
- [x] T040 Review pass 2: sweep acknowledges rows only if unchanged since the read (`mark_synced_by_url(.., read_at)`); attach route sends the saved `merged_at`; a hosted non-GitHub base remote no longer falls back to a GitHub remote (local-path mirrors still do). **Accepted limitation (not changed):** the hold that keeps a merge from the remote while discovery is incomplete is in memory; a restart in that window can let the sweep send the merge. Making it durable needs a schema change or leaving rows open, which would reintroduce indefinite open merges. The remote's own check is existing remote semantics.
- [x] T041 Review passes 3-5: open PR owned by another workspace blocks the merge intent and the tracked-merge gate (`ApplyReport.blocked`); first sync of a merged/closed row is PUT then PATCH so every linked issue is reevaluated; `host:path` remotes count as hosted; ack version is taken before the provider is read; known open PR skips deferral. **Not changed (out of scope / accepted):** (a) a workspace branch renamed while a lookup is in flight (rename during a ~seconds window; the next cycle uses the new name, and an attach can only follow an exact head match at lookup time); (b) a branch name with 1000+ PRs makes the lookup fail closed (`gh` pages internally; truncation is an error, never a silent partial list); (c) the in-memory merge-sync hold across a restart (see T040).
- [x] T042 Review pass 6 (resolved in T043; original findings kept for the record): (1) the merge hold is in memory, so a restart while discovery is incomplete can let the sweep send the merge to the remote; a durable hold needs a schema change or leaving merged rows open (rejected: indefinite open merges). (2) A merged row discovered beside an open PR owned by another workspace is still queued for remote sync (local archive is blocked). (3) An ambiguous set with one open candidate is retried as `Unknown`; if that candidate later closes, the retry can archive on the old merge. (4) The merge-time `discover_now` runs inline in the tracked poll. All four are narrow windows around the same hold and need one design decision (persist a "merge pending discovery" marker) rather than more patches.
- [x] T043 Stage 11 durable hold: migration `pull_requests.archive_hold` replaces the in-memory `deferred_archives`, `try_archive_workspace`, `retry_deferred_archives`, `discover_now` and the `held` sweep argument. `record_merge` persists merge and hold atomically; `get_pending_sync` applies the hold in SQL; the discovery loop decides holds (retrying unknown lookups each tick) and writes hold clearance plus intent in one transaction; `RepoLookup::OpenSibling` and open-owned-elsewhere give `open_sibling` (never archives, held from the remote). Resolves all four pass 6 findings and supersedes the T040/T041 accepted limitation about the in-memory hold. Tests: `pr_discovery` (restart on a file DB, crash window, siblings, unknown retry, single transition, snapshot) and `pr_monitor::sweep_tests` (hold exclusion, restart).
- [x] T044 Codex review of T043: the link route skips held merged rows; `open_sibling` is terminal (remote Done would otherwise archive after an unmerged close). **Not changed (out of scope, narrow configs that also held the merge before):** (a) a closed tracked row is not refreshed when its head is ambiguous; (b) two active workspaces with the same repo and branch identity keep a tracked merge `pending` because discovery skips the lookup; (c) a GitLab base with a GitHub `pushDefault` is `Indeterminate`, so it keeps a multi-repo merge `pending`.
- [x] T045 Codex review of T044: link route and sweep share one predicate (`MERGE_HELD`); an `open_sibling` hold excludes only its own merge. **Also not changed:** link route sends newest first with no sibling-first ordering (predates this work); a workspace deleted during a lookup (no FK on `pull_requests.workspace_id`). **Not changed (previously recorded or predating this work):** workspace branch rename while a lookup is in flight (T041a), `url.*.pushInsteadOf`, millisecond-precision acknowledgement in `mark_synced_by_url`, the five-minute cooldown after a failed lookup for a workspace without a held merge (held merges are retried every tick). No route-level test for the link skip; `has_merge_hold` is covered in `pr_discovery` tests.
- [x] T046 Codex review of T045 returned only items already listed above plus one new out-of-scope race: a create/link route's background PUT can land after the sweep's newer state (the remote has no stale-write guard; predates the durable hold). Review stopped here by instruction: no finding touches the hold, restart or sibling criteria.
