# Implementation plan

## Summary and technical context

Rust, Tokio, DashMap and SQLite. Reuse the existing guard, conditional update and queue consumer. No public contracts or migrations change.

1. In crates/services/src/services/container.rs separate uncertainty about local spawn from a cancelled worker launch. Make interrupted worker launches eligible for the conditional stop and clean up after success. Keep the stale Preparing veto until the live guard is gone.
2. In crates/local-deployment/src/container.rs mark the local boundary explicitly. Use the shared stop helper for the guarded update. Publish a resend diagnostic on an undispatched coding turn without changing history.
3. In crates/server/src/routes/workspaces/mcp_refresh.rs and sessions/queue.rs provide a consumer for a committed workspace restart after proof of stop. Claim via crates/services/src/services/queued_message.rs, honoring cancellation and any previous claim. Use the same follow-up launch as ordinary restarts.
4. Test aborted launch, protection, late job insertion, repeat stop and competing queue consumers. Verify using focused Rust tests, formatting and review.

## Constitution check

II, VI, XII, XV and XXVIII hold. Test both winning orders, use the existing SQLite predicate and a single claim, release locks before awaits, keep uncertain work recoverable and preserve accepted input.
