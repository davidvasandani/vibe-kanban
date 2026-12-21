# Clarifications (VAS-1352)

No external answers were supplied; resolved from the issue text and existing behaviour.

1. **Short poll vs websocket push** — The issue asks for a websocket push, with the poll as a 60s fallback. This change
   uses a 2s bounded short poll while any summary is stale (same ≤5s latency target, no new wire protocol). Websocket push
   is deferred to a follow-up (FR-012). Decision: accepted for this change; stated in the PR.
2. **Archived scope "visible"** — Each request touches only the scope it asks for (archived=true marks the archived list
   viewed). Archived workspaces use the same policy but the UI rarely requests them, so they stay near-zero cost.
3. **Restart state** — State is in-memory; after a restart every workspace is "never computed". Only visible ones refresh
   immediately; others are staggered by the queue (concurrency 2, PSI gate).
