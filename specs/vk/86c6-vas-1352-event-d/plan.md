# Plan: event-driven, demand-driven diff stats (VAS-1352)

See `technical-spec.md` for full design. Grounded file map:

| Area | File | Change |
|---|---|---|
| Fingerprint | `crates/services/src/services/workspace_fingerprint.rs` (new), `services/mod.rs` | stat `index`, `HEAD`, branch ref, `packed-refs`, root; resolves `.git` file → gitdir (see `crates/git/src/lib.rs:249` for gitdir helper) |
| Cache/queue | `crates/services/src/services/workspace_diff_stats.rs` | slot meta, `snapshot`, `store`, `mark_dirty*`, `touch_viewed`, pure `decide`, `DiffStatsRefresher` (priority, 2 workers, PSI gate) |
| Summaries | `crates/server/src/routes/workspaces/workspace_summary.rs` | non-blocking via snapshot + enqueue; `stats_stale` |
| Events: exit | `crates/local-deployment/src/container.rs` (~3239, ~4316) | `invalidate` already sets dirty; also enqueue |
| Events: start | `crates/services/src/services/container.rs` `start_execution_admitted` (~2929) | mark dirty |
| Events: git ops | `crates/server/src/routes/workspaces/git.rs`: merge, push, force_push, change_target_branch, rename_branch, rebase, abort/continue; `routes/workspaces/core.rs` archive/unarchive; `pr.rs` merge_pr | `mark_dirty` on success |
| Target move | `change_target_branch` + wherever `fetch_remote_branch` updates `origin/<target>` | `mark_dirty_many` for workspaces with matching repo+target (query `workspace_repos`) |
| Diff stream | `crates/services/src/services/diff_stream.rs` / `routes/workspaces/streams.rs` | touch_viewed + store stats |
| Types | `crates/server/src/bin/generate_types.rs` → `shared/types.ts` | regenerate (`stats_stale`) |
| Frontend | `packages/web-core/src/shared/hooks/useWorkspaces.ts` | `refetchInterval` function |
| Docs | `wiki/coordinator-nfs-load.md` | new section |

## Constitution check
- XVII (new): request path non-blocking, event/fingerprint-driven, single-flight, bounded — core of the plan.
- VI: extends `DiffStatsCache` rather than a parallel cache; legacy API/tests retained.
- II: tests per acceptance bullets. III: worker-side compute, websocket push, untrackedCache deferred.
- XV: no destructive paths touched; `get_worktree_status` callers unchanged.
