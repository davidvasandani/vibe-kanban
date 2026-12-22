# VAS-1458 · Prior knowledge

- [Coordinator NFS load](../../../wiki/coordinator-nfs-load.md) documents the
  two-worker queue, generation checks and last-known fallback. Local and
  clustered exits enqueue work. Preserve the shared limits. An invalidated
  result can populate last-known without being a fresh publication.
- [Stream settlement](../../../wiki/awaited-stream-settlement.md) explains
  endpoint and host keyed socket sharing. Extend the existing patch state
  consistently for every consumer and preserve snapshot recovery.
- [Poller grouping](../../../wiki/vk-pollers.md) and
  [carousel](../../../wiki/workspace-carousel-view.md) depend on summaries.
  Preserve all-session poller state, PR metadata and affinity when applying
  counts. Avoid a subscription or a new bulk fetch per row.
- The original feature spec deferred FR-012. Its proposed short stale polling
  did not ship. This task replaces the actual 15 s interval with a 60 s fallback.
