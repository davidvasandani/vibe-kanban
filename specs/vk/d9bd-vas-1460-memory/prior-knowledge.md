# Prior knowledge for VAS-1460 (memory-aware placement)

Sources: `wiki/` (the project knowledge base), searched for scheduler,
placement, admission, memory, labels, and tests.

## worker-execution-hardening.md

- **Admission refusal.** When PSI `full avg60` for memory or IO is at least
  `VK_WORKER_ADMISSION_MAX_PRESSURE` (40%), the worker returns 503.
  - The heartbeat carries `admission_refusing`.
  - The scheduler adds +1000 to the score instead of excluding the worker.
  - **Why:** placement is sticky, and excluding the worker would fail
    workspace creation whenever every node is busy.
  - **Lesson for this task:** the heavy-memory rule must likewise never refuse
    placement. Fall back to the node with the most headroom.
- **Per-execution memory cgroups.** Each execution gets its own cgroup with
  homelab's `VK_WORKER_EXECUTION_MEMORY_HIGH/MAX` at 40%/50%. They bound one
  execution on a node, but do not stop two heavy workspaces from co-locating.
  That complements this task rather than replacing it.
- Placement is sticky. The pressure penalty affects only new placement.

## refused-execution-recovery.md

- `WorkerUnavailable` carries `worker_node_id`.
- The frontend's `shared/lib/workerRecovery.ts` and `workerPlacement.ts`
  (`isWorkerEligible`) mirror scheduler rules on the client. If server-affinity
  UI work reads `resource_snapshot`, keep it consistent with these helpers.
- `rankAlternativeWorkers` sorts by `load_1m`, then executions, then id. It
  does not need to know about memory for this task: it ranks recovery
  suggestions, not automatic placement.

## workspace-creation-reliability.md

- Workspace creation runs in phases: context, then placement, then
  container start. A competing placement on the same workspace is guarded by
  `reserve()`'s compare-and-set (`placement_state='local' AND worker_node_id
  IS NULL`).
- Nothing serializes placements of *different* workspaces. Two creates at the
  same time read the same state, so a process-wide placement mutex is needed
  for the heavy count to be accurate.

## sqlite-transaction-hygiene.md

- Do not hand-roll `BEGIN`/`COMMIT`.
- Keep any transaction short. A plain read query followed by the existing
  compare-and-set `UPDATE` is fine.

## host-env-sensitive-tests.md

- Some `worker` crate tests read host env (`GIT_CONFIG_*`,
  `VK_GITHUB_PAT_*`). Unset those when running `cargo test -p worker`.
- A label-env parser test must not depend on the real process env. Make the
  parser take a lookup or iterator.
- Cold `cargo test` of these crates can exceed the 10-minute tool timeout.
  Run with `timeout` in the foreground, or build first.

## Gaps (no prior pages)

- Nothing exists yet on worker labels, total-memory reporting, or repo
  resource classes. This task creates that knowledge.
