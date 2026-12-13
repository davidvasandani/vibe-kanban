1. Extend the provider lookup to return enough head repository and branch identity to reject ambiguous results.
2. Add idempotent registration for a workspace repository and PR. Discover candidates before polling tracked rows in crates/services/src/services/pr_monitor.rs.
3. Exercise open, already merged, closed, ambiguous, and repeated discoveries against the existing transition and archive paths.
4. Verify, review independently, document and merge.
