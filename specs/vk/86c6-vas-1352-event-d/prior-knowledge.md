# Prior knowledge (VAS-1352)

Source: `wiki/INDEX.md` search for diff stats / NFS / summaries.

## wiki/coordinator-nfs-load.md (vk/78a5, vk/b923, vk/2b38)
- NFS cost is GETATTR round trips; load scales with open clients. `/proc/pressure/io` and `procs_blocked`
  MISS NFS waits (D-state, not io_schedule) — so the issue's "IO PSI some avg10" gate is a weak signal; keep it
  as an extra guard but also bound by concurrency. Count D-state threads via node-metrics `cpu.uninterruptible_tasks`.
- Existing `WORKSPACE_DIFF_STATS`: single-flight per slot; leader runs in its own `tokio::spawn` owning
  `OwnedMutexGuard` + permit (spawn_blocking outlives dropped futures); generation invalidation; `last_known`
  in a sync mutex (readable while leader holds `state`), survives invalidate, never counts as fresh; failures
  (`None`) not cached and never answered with last_known after a finished failure; incomplete results retried <=60s.
- Rejected earlier: NFS mount tuning (nocto/actimeo), a *blind* background refresher (works when nobody looks),
  client-side throttling alone. New design is event/fingerprint-gated, so it is not a blind refresher.
- Remote exits invalidate through `finalize_remote_execution`; the remote path is the one that matters.
- VAS-1140 (`source-checkout-mirror`): bounded, single-flight, process-group fencing for git work.

## Prior specs
- specs/vk/4da9-vas-1383-diff-st: diff base = merge-base(worktree HEAD, target); stats unchanged by this task.
