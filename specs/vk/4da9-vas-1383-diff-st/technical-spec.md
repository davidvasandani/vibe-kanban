# VAS-1383 technical spec
- Diff base = merge-base(worktree HEAD, resolve_base_commit(target)); new `GitService::get_diff_base_commit(worktree, target)`. Recorded branch is no longer used for diffs/stats (callers: diff_stream stats, recompute_base_commit, local-deployment container live stream).
- Budget: `DiffBudget` (bytes + files) per stream; caps 8 MB / 500 files (was 200 MB bytes only). Beyond cap: `content_omitted: true` + line stats. Reset on stream reset.
- Not done: dedicated "N more files not shown" wire signal (UI can count `contentOmitted`).
- Tests: crates/git/tests/stale_base_branch.rs, diff_stream.rs budget_tests.
