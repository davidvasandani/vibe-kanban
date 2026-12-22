# VAS-1458 tasks

## Publication
- [x] T001 Implement and test bounded, generation-safe notifications and revision reads in crates/services/src/services/workspace_diff_stats.rs.

## Transports after T001
- [x] T002 [P] Add the HTTP revision in crates/server/src/routes/workspaces/workspace_summary.rs and regenerate shared/types.ts.
- [x] T003 [P] Extend the scoped workspace snapshot and live JSON Patch stream with tests in crates/services/src/services/events/streams.rs.

## Sidebar after T002 and T003
- [x] T004 [P] Merge versioned counts and set both fallback intervals in packages/web-core/src/shared/hooks/useWorkspaces.ts.
- [x] T005 [P] Test pushed counts, ordering, metadata, failures and cadence in packages/web-core/src/shared/hooks/useWorkspaces.test.tsx.

## Integration after T004 and T005
- [x] T006 Format and verify the changed Rust and shared web files. Record verification results here.

## Verification

- Frozen install and repository formatting completed. Focused ESLint and Prettier checks passed.
- Type generation, the generated contract check and web-core type checking passed.
- 48 focused Rust tests passed, including the turn-exit queue, superseded results, both list streams and an archive transition.
- 23 Vitest cases passed across useWorkspaces and sharedJsonPatchStream, including a rendered sidebar row and simulated 60-second polling.
- The timing test uses deterministic work in the real queue. Live NFS latency remains unmeasured.
