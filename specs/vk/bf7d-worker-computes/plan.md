# Technical plan for worker turn counts

[Feature spec](spec.md) · Rust 2024, Tokio and serde, existing Git CLI/libgit2 and worker journal.

1. Extend crates/cluster-protocol/src/lib.rs additively. Keep the existing version and digest identity for advisory data. Test missing fields and populated evidence.
2. In crates/git/src/{cli,lib}.rs use the existing temporary-index diff with the same target resolution, exclusions and line counting. Expose dirtiness from its status and use bounded subprocesses. Reuse this in crates/worker/src/execution.rs after an actual exit. Validate paths and omit failed results.
3. In crates/services/src/services/workspace_diff_stats.rs fence older pending/in-flight refreshes and protect dispatch generations through tracker lifetime. A running worker with expected counts should not trigger redundant summaries scans.
4. In crates/local-deployment/src/container.rs pass targets, consume matching evidence before terminal visibility, then reuse the dirty set with existing commit and mirror logic. Retain the existing fallback on any uncertainty. Leave local execution, sync, HTTP contracts and persisted schema alone.
5. Check serde, real repository and journal tests, cache concurrency, next-poll and commit behavior. Review against origin/main.

Constitution checks pass by design. Preserve worker evidence and path authority (XVIII), keep metadata out of agent output (IX), use hook-isolated and bounded Git (LIX, LXI), and keep summaries synchronous and generation-safe (request-path principle).
