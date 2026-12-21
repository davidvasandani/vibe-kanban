# Tasks (VAS-1352)

## Layer 1 (foundations, parallel)
- [ ] T001 [P] Fingerprint module + tests: `crates/services/src/services/workspace_fingerprint.rs`, `crates/services/src/services/mod.rs`
- [ ] T002 [P] Frontend `refetchInterval` fn (60s / 2s while stale, bounded): `packages/web-core/src/shared/hooks/useWorkspaces.ts`

## Layer 2 (cache core)
- [ ] T003 Slot meta, `snapshot`, `store`, `touch_viewed`, `mark_dirty(_many)`: `crates/services/src/services/workspace_diff_stats.rs`
- [ ] T004 Pure `decide` policy + tests: `crates/services/src/services/workspace_diff_stats.rs`
- [ ] T005 `DiffStatsRefresher` queue (priority, dedupe, 2 workers, PSI gate) + tests: `crates/services/src/services/workspace_diff_stats.rs`

## Layer 3 (wiring, parallel)
- [ ] T006 [P] `/summaries` non-blocking + `stats_stale`: `crates/server/src/routes/workspaces/workspace_summary.rs`, `shared/types.ts` (regen)
- [ ] T007 [P] Process start/exit events: `crates/services/src/services/container.rs`, `crates/local-deployment/src/container.rs`
- [ ] T008 [P] Git-op/archive/PR-merge/target-move events: `crates/server/src/routes/workspaces/git.rs`, `core.rs`, `pr.rs`
- [ ] T009 [P] Diff stream write-through + touch_viewed: `crates/services/src/services/diff_stream.rs`, `crates/server/src/routes/workspaces/streams.rs`

## Layer 4
- [ ] T010 Docs: `wiki/coordinator-nfs-load.md`
- [ ] T011 `cargo test`, clippy, `pnpm run check`, `pnpm run format`
