# VAS-1458 · Live workspace summary counts

Implement the deferred VAS-1352 FR-012. A connected sidebar should show the
latest uncommitted file, added line and removed line counts within about five
seconds of normal turn completion, without waiting for a summaries request.

- Publish a bounded, best-effort update when a workspace refresh commits its
  result. Honor the cache generation fence and partial/failed computation policy.
  Include identity, all three counts and freshness. A zero is a real count.
- Reuse the existing workspace WebSocket and isolate active and archived lists.
  Preserve the existing snapshot, workspace lifecycle events and reconnect path.
  Avoid per-client git work or waiting on slow consumers.
- Keep the initial summaries read. Merge pushed data without losing unrelated
  summary metadata or letting an older response undo a newer update. Use 60 s
  fallback polling for both lists. Recover after missed events.
- Verify successful and rejected publication, stream routing and serialization,
  sidebar merging and fallback cadence. Bound the acceptance target by ordinary
  queue and git latency. Never bypass cache limits to meet it.

No new service, deployment changes, persistent schema, or separate socket.
