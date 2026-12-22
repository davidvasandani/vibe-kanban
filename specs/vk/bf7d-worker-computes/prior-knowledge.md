# Project knowledge for bf7d-worker-computes

Searched wiki/INDEX.md and topic pages for VAS-1352, diff stats, worker journals and completion.

- [Coordinator NFS load](../../../wiki/coordinator-nfs-load.md) explains how the 15-second poll reads last_known synchronously. A start dirties the slot, an exit schedules a bounded refresh. Preserve fingerprint-before-compute ordering, generation checks, partial retries, and queue deduplication. In particular a stale in-flight compute could still write last_known. Check both publication paths.
- [Worker journal](../../../wiki/worker-journal-agent-stream-boundary.md) separates product metadata from stdout. Use typed terminal evidence so counts cannot surface in agent output.
- [Coordinator handoff](../../../wiki/coordinator-restart-handoff.md) explains terminal replay, persisted cursors and reattachment. Do not acknowledge early or assume a restarted tracker has the original in-memory generation.
- [Worker hardening](../../../wiki/worker-execution-hardening.md) documents synthetic failures and cancellation. Allow terminal events without counts and preserve the job outcome.
