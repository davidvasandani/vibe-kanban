# Codex review (VAS-1352)

Five `codex review --base origin/main` rounds. Fixed: start-event vs fingerprint gate, target-ref coverage for
non-origin remotes, failure retry, in-flight dedupe (two workers on one slot, racing polls), partial results and
safety TTL while running, queued/in-flight reported stale, refresh on open, session-reset invalidation,
remote-sync stats published to the cache, slot created before generation capture.

Not changed (accepted, stated in the PR):
- Remote-sync `compute_and_publish` runs outside the 2-worker queue (it already ran git there before this change;
  it now also serves the cache so the exit does not compute twice).
- With a remote client configured, push/force-push/archive/rename handlers already compute stats for sync, and the
  mutation middleware additionally queues one background refresh (bounded by the queue).
- The first round flagged `crates/remote` release tracking: stale local `main` base, not part of this diff.
