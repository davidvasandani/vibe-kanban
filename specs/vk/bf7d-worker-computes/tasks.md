# Tasks

## Independent foundations
- [x] T001 [P] Define optional wire data and test compatibility in crates/cluster-protocol/src/lib.rs. Update literals in crates/worker/src/{recovery,journal,cancellation}.rs, crates/worker/tests/restart_and_replay.rs, crates/services/src/services/cluster/reconcile.rs and crates/server/tests/dispatch_recovery.rs.
- [x] T002 [P] Expose status with bounded worktree diffs and prechecked commits in crates/git/src/cli.rs and crates/git/src/lib.rs.
- [x] T003 [P] Fence cache writes and test next-poll and race behavior in crates/services/src/services/workspace_diff_stats.rs.

## Integration after foundations
- [x] T004 [P] Compute counts after exit and test the journal in crates/worker/src/execution.rs, crates/worker/Cargo.toml and Cargo.lock.
- [x] T005 [P] Dispatch inputs, consume evidence, retain fallback and test automatic commit selection in crates/local-deployment/src/container.rs.

## Review follow-up

- [x] T007 Share pre-scan fingerprints in crates/git/src/workspace_fingerprint.rs, crates/git/src/lib.rs and crates/services/src/services/workspace_fingerprint.rs. Recheck worker linkage, maintain safety refreshes and preserve unrelated stamps through T001, T003, T004 and T005.
- [x] T008 Serialize exit with cancellation, treat symlinks as link text and recheck commit selection after database awaits in crates/worker/src/execution.rs, crates/git/src/lib.rs and crates/local-deployment/src/container.rs.
- [x] T009 Check effective repository paths and fingerprint freshness around commits in crates/git/src/lib.rs, crates/worker/src/execution.rs, crates/services/src/services/workspace_diff_stats.rs and crates/local-deployment/src/container.rs.

- [x] T010 Bound completion probes in crates/local-deployment/src/container.rs and detect changes to MERGE_HEAD in crates/git/src/workspace_fingerprint.rs with regression tests.
- [x] T011 Verify the original fingerprint on all exits and preserve the untracked-file setting in crates/local-deployment/src/container.rs, crates/services/src/services/workspace_diff_stats.rs, crates/worker/src/execution.rs and crates/git/src/cli.rs.

- [x] T012 Checkpoint exit evidence before scanning in crates/worker/src/execution.rs, aggregate diffs one file at a time in crates/git/src/lib.rs and retain pending slots in crates/services/src/services/workspace_diff_stats.rs.

- [x] T013 Preserve fallback after a follow-up starts and compare service accounts’ global excludes and untracked-file settings before accepting a worker snapshot.

- [x] T014 Reject nonregular Git pointers and route repository-specific host ignore rules and conditional includes to fallback.

- [x] T015 Isolate blocking Git library reads in a bounded worker subprocess and cover loose-ref pipes and command-line status overrides.

- [x] T016 Skip advisory work on failed exit checkpoints and compare Git status settings including case matching and global attributes.

- [x] T017 Omit per-turn stats from recurring heartbeat copies while retaining evidence for explicit replay and recovery.

## Verification
- [x] T006 Format and run the relevant Rust tests across T001–T005.
