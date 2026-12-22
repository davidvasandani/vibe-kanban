# Implementation plan · VAS-1458

## Technical context and structure

1. In crates/services/src/services/workspace_diff_stats.rs serialize successful
   publication with invalidation under the slot metadata mutex. Give the
   accepted result a revision and wake bounded Tokio subscribers by ID.
2. In crates/services/src/services/events/streams.rs subscribe before loading
   workspace rows. Combine notifications with filtered workspace events after
   initial state and Ready. Track IDs so only current members receive stats and
   handle additions, removals, reconnect and lag without database fanout.
3. In crates/server/src/routes/workspaces/workspace_summary.rs read each
   workspace revision alongside its cached counts. Regenerate shared/types.ts.
4. In packages/web-core/src/shared/hooks/useWorkspaces.ts combine the map from
   the shared stream with the React Query snapshot at render time. Use the
   HTTP revision for each row to resolve races with that workspace’s pushes. Preserve host
   keys, timeout and focus handling. Poll each scope every 60 seconds.
5. Validate publication and stream ordering in Rust and use fake time with
   the mounted hook in useWorkspaces.test.tsx. Run formatting and checks.

## Constitution check

Pass before and after design. No worktree I/O in either transport, no new
service, no persistent writes. Shared logic stays in web-core. The cache owns
ordering, the workspace stream owns membership, and enrichment remains optional.
