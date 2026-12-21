# Tasks (VAS-1352)

Revised after the issue-thread reply: UI poll stays 15s (no frontend change); PSI gate dropped; remote exits hooked via `finalize_remote_execution`.

## Layer 1
- [x] T001 [P] Fingerprint module + tests: `crates/services/src/services/workspace_fingerprint.rs`, `mod.rs`
- [x] T002 [P] ~~Frontend refetchInterval~~ — dropped: UI keeps its 15s poll; updates land on the next poll (no ws push, FR-012 deferred)

## Layer 2 (cache core, `crates/services/src/services/workspace_diff_stats.rs`)
- [x] T003 Slot `Meta`, `plan_for_request`, `touch_viewed`, `note_changed`, `invalidate_many`
- [x] T004 Pure `decide` + tests (incl. running-vs-dirty: start event must not force recompute)
- [x] T005 Prioritized refresh queue (2 workers, dedupe, priority order) + tests

## Layer 3 (wiring)
- [x] T006 [P] `/summaries` non-blocking + `stats_stale`: `workspace_summary.rs`, `shared/types.ts`
- [x] T007 [P] Process start (`services/container.rs`) and exit: local monitor AND `finalize_remote_execution` (`local-deployment/container.rs`)
- [x] T008 [P] Git ops / PR merge / repos / archive via `note_worktree_mutation` middleware: `routes/workspaces/mod.rs`. Fetch-path finding: there are several writers of `origin/<target>` (`get_remote_branch_status`, background target fetch, `rebase_branch`, workspace-manager creation), so target moves are detected through the fingerprint (target refs + packed-refs), plus `/git/target-branch` via the middleware
- [x] T009 [P] Diff stream open -> `touch_viewed`: `routes/workspaces/streams.rs` (stats write-through deferred)

## Explicit tests (required by the issue)
- [x] T012 event invalidation: exit, git op, target move each mark dirty (`events_mark_dirty_and_recompute_each_kind`)
- [x] T013 unchanged fingerprint => no recompute (`an_unchanged_fingerprint_is_not_recomputed`)
- [x] T014 visible running workspace recomputed at most once per 30s (`a_visible_running_workspace_recomputes_at_most_once_per_30s`)
- [x] T015 request path never awaits git (`the_request_path_never_awaits_git`)
- [x] T016 `decide`: running workspace + start-event dirty is not recomputed

## Layer 4
- [x] T010 Docs: `wiki/coordinator-nfs-load.md`
- [x] T011 `cargo test`, clippy, `pnpm run generate-types`, `pnpm run check`, `pnpm run format`
