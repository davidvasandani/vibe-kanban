# Coordinator NFS load: diagnosing it and keeping bulk git work shared

Every workspace worktree lives on NFSv3 (`/srv/vibe-kanban-shared`). On NFS,
each `lstat` in `git status` is a GETATTR round trip, so work that walks many
worktrees costs round trips, not CPU. Full numbers:
`docs/analysis/coordinator-nfs-io-pressure.md`.

## Signature, and the metrics that miss it

- A load far above the core count, idle CPU, and many `git -C
  /srv/vibe-kanban-shared/…` processes mean NFS wait.
- **`/proc/pressure/io` stays near 0 and so does `/proc/stat` `procs_blocked`.**
  Both count only `io_schedule` waiters. NFS RPC waits put tasks in D state
  and raise the load without counting as I/O waiters.
- Count D-state tasks directly. Count **threads**, not processes:
  `/proc/[pid]/stat` shows only the leader's state, and the server blocks its
  `spawn_blocking` workers. `node-metrics` reports this as
  `cpu.uninterruptible_tasks` (it walks `task/*/stat` for multithreaded
  processes), and the CPU panel flags it when it reaches the core count.
- Tools: `scripts/nfs-io-baseline.sh 60` on think2 gives per-op NFS rates
  from `/proc/self/mountstats`, git spawns by the server, D-state tasks and
  PSI. `node scripts/time-workspace-summaries.mjs` times the summaries
  endpoint directly. The service account can `ssh think2` from any worker.

## Root cause found (2026-09-26)

`useWorkspaces` originally polled `POST /api/workspaces/summaries` for **both** the active
and the archived scope every 15 s on every client. Each workspace ran
`GitCli::diff_status` (read-tree, status, add, diff) plus blob reads. A
request took 34–43 s, longer than the poll interval, so each open tab kept two
sweeps running without pause. The result was about 24k GETATTR/s and load
about 21. With no client open: 0 git spawns and load 2.4. **Load on the
coordinator scales with open clients.** Look there first.

## The rule: bulk scans go through a shared single-flight cache

`services::workspace_diff_stats::WORKSPACE_DIFF_STATS`:

- One slot per workspace. The leader computes and joiners wait on the slot
  lock. A process-wide 4-permit semaphore bounds the work across all requests,
  never per request.
- **Tiered staleness.** 30 s while a process is running, 5 min when idle,
  60 min when archived. Any execution-process exit invalidates the entry,
  through both the local exit monitor and `finalize_remote_execution`. Agents
  usually run on workers, so the remote path is the one that matters.
- **Generation-based invalidation.** A computation that started before an
  invalidate never publishes its result.
- **The leader runs in its own `tokio::spawn`,** owning the `OwnedMutexGuard`
  and `OwnedSemaphorePermit`. Gotcha: `spawn_blocking` work continues after
  the awaiting future is dropped. If the lock and permit live in the request
  future, a cancelled request frees them while its git processes keep
  running, which breaks both single-flight and the concurrency bound.
- **Partial results.** `compute_diff_stats` skips a repo whose base lookup or
  diff fails. `compute_diff_stats_outcome` reports `complete: false` for that
  case. Such a result is served, but it is retried within 60 s instead of
  being cached for the whole tier. `None` is never cached.

## Bound the response, not just the work (2026-09-29)

The cache bounds the **work**. It does not bound **one request's latency**.
The summaries handler still awaited every workspace's stats, so each row's
cheap metadata (process status, unseen turns, PR, affinity) waited on the
slowest `git status`. Measured from a worker: 0.27 s, then 16.6 s, then 1.8 s
for 204 active rows. On mobile the rows rendered blank.

- `DiffStatsCache::get_within(id, max_age, deadline, compute)` waits at most
  `deadline`. If the fresh value misses it, the call returns the slot's
  `last_known` stats (`None` if never computed). The spawned leader keeps
  running and publishes, so the next poll is a hit. Missing the deadline
  starts no extra compute, and a caller queued behind a leader just reads the
  fallback.
- `last_known` lives in a sync mutex beside the async `state` lock, because
  a leader holds `state` for the whole computation. It is written on every
  successful compute, **including one invalidated mid-flight**, and it survives
  `invalidate`. It is a display fallback, never "fresh": a recompute that
  fits the deadline always wins.
- A compute that **finished and failed** still returns `None`, not
  `last_known`. A failure can mean the worktree is gone, and old numbers
  would mislead.
- The budget is **request-wide** (`SUMMARY_DIFF_STATS_BUDGET` = 3 s, one
  deadline taken before `buffer_unordered`). A per-item timeout would still
  add up to about N/concurrency × timeout. Items that reach the buffer after
  the deadline get a zero duration. `tokio::time::timeout` polls the inner
  future once first, so an immediate fresh hit is still served.

Rejected alternatives: tuning NFS mount options (`nocto` or a long `actimeo`
breaks cross-host coherency; homelab principle 120), a background refresher
(does work when nobody is looking), and client-side throttling alone (N
devices still multiply the work).

A second instance of the same signature (VAS-1140) came from an untimed,
per-request `git push` into the operator checkout: 44 concurrent pushes and a
load of 127. See [[source-checkout-mirror]] for the bounded, single-flight
rewrite and the process-group fencing rules.

## Change-driven diff stats (VAS-1352, 2026-12-21)

The timer-based tiers above still cost ~4,000 statuses/hour against ~9 workspaces
that actually changed. `/summaries` no longer computes anything:

- **Request path is non-blocking.** `DiffStatsCache::plan_for_request` returns
  `last_known` plus `stats_stale` at once and queues whatever `decide()` asks for.
  The old 3 s budget and `get_within` call are gone from the route (the legacy
  `get_or_compute`/`get_within` API remains for tests and other callers).
- **Per-slot `Meta`** (sync mutex): `dirty`, `refreshing`, stat `Fingerprint`,
  `last_viewed`, `last_fp_check`, `last_full`, `last_failed`. A never-computed slot
  is treated as needing a recompute.
- **`decide()` is a pure function** (table-tested): visible (<=2 min) + dirty/never
  -> recompute now; running + visible -> fingerprint check at most every 30 s (the
  start event dirties the slot but must NOT force a recompute; the exit event gives
  the final one); visible clean -> fingerprint check every 2 min; hidden clean ->
  hourly; safety TTL 6 h; failures back off 60 s.
- **One prioritized queue, 2 workers** (`COORDINATOR_REFRESH_CONCURRENCY`): visible
  running > visible dirty > dirty > safety TTL, one entry per workspace. No PSI
  gate: `/proc/pressure/io` misses NFS waits (see above), so the worker bound is
  the real limit.
- **Fingerprint** (`workspace_fingerprint.rs`): `(mtime,size)` of gitdir `index`
  and `HEAD`, the branch ref, `packed-refs`, the target refs
  (`refs/remotes/origin/<target>`, `refs/heads/<target>`) and the worktree root,
  about 5 ms over NFS. Captured *before* a compute so a write during it shows as a
  change next time. Known limit: an in-place edit of a tracked file outside VK that
  touches neither index nor root dir waits for the 6 h TTL or opening the workspace.
- **Events.** Process start -> `invalidate` only. Process exit (local exit monitor and
  `finalize_remote_execution`, the main path on the cluster) -> `note_workspace_changed`
  (dirty + queued refresh). VK git ops, PR merge, repo changes and workspace
  update/archive/delete -> one middleware (`note_worktree_mutation`) on the workspace
  router. A fetch that moves `origin/<target>` is seen through the fingerprint (every
  fetch path writes that ref: `get_remote_branch_status`, the background target
  fetch, `rebase_branch`), not through per-site hooks. Opening the diff stream
  marks the workspace viewed.
- **Prune** is by last touch with an 8 h retention (longer than the 6 h TTL, else a
  clean entry is forgotten and fully recomputed).
- **Review lessons (five Codex rounds).** (1) Dedupe must be by *in-flight*, not just
  pending: a job popped from `pending` is no longer visible there, so a follow-up for the
  same workspace occupied the second worker blocking on the slot lock. `Queue.in_flight`
  keeps follow-ups queued, and polls skip enqueue under the same queue lock. (2) The
  policy order matters: never-computed, then safety TTL and expired failure/partial
  backoff, only then the running fingerprint gate, otherwise a long agent turn
  hides a failure or a fingerprint-blind edit until it exits. (3) A failed compute must
  leave the slot dirty or an unchanged fingerprint skips the retry forever. (4) A start
  event dirties the slot, so a fingerprint check must not require `!dirty`. (5) The
  generation read for `store_if_current` must create the slot, or an invalidation
  during the compute is lost. (6) `codex review --base main` against a stale local
  `main` reviews unrelated history: use `origin/main`.
- **Build note.** Linking large tests on NFS can trigger SIGBUS. On think3 and
  think4 keep Cargo's target tree in the shared workspace. Temporary linker
  scratch files can be local while Cargo artifacts stay on the share.

## Worker completion counts (vk/bf7d-worker-computes, 2026-12-22)

This completes VAS-1352 FR-011 and changes the remote exit path described
above. A successful worker scan populates the same cache that feeds
the workspace stream and the next `/summaries` read.

- The coordinator pins the workspace cache generation at dispatch and sends
  optional `diff_targets` keyed by repository directory. They do not change
  the execution digest. A worker with a recovery store checkpoints the observed
  exit before attempting optional work. If the write fails it skips the scan.
- The worker uses its own warm NFS cache. One isolated scan at a time has a
  15 second budget including queue time. Isolation lets the worker stop a
  blocked Git library read. The worker sums each file as it goes and sends
  only a complete result in `TerminalEvidence.diff_stats`. Journal replay,
  recovery and explicit inventory retain it. Heartbeats omit the field to
  avoid retransmitting fingerprints for every retained job on every tick.
- The coordinator compares pre-scan metadata in sorted worktree order and calls
  `DiffStatsCache::store_if_current` before advertising completion. A successful
  publication advances the generation. Older queued and running refreshes
  cannot overwrite even the last known counts.
- Counts compare each worktree with its target. Automatic commits use the
  independent list of repositories dirty against HEAD. A clean worktree can
  have a nonzero target diff and a reversal can have zero counts. The coordinator
  selects known repositories from that list and calls `commit_prechecked`.
  A normal commit only updates the cached index and branch stamps. A moved
  target, completed merge or other changed stamp requires a new comparison.
- Missing evidence, restart without the dispatch generation, timeout, divergent
  Git status settings and unsupported repository-specific ignore rules use the
  coordinator fallback. Queue it after follow-up handoff so the next process
  start cannot discard it. Preserve that next turn's generation. External
  in-place edits after worker preflight may escape the metadata checks until
  another turn, opening the workspace or the safety refresh.

To investigate unexpected coordinator `git status`, check for missing terminal
stats, mismatched stamps or a new generation first. Distinguish these from
explicit Git operations and independent safety refreshes. The worker journal
test checks counts and commit selection across two repositories. The
`worker_completion` and `workspace_diff_stats` tests cover next-poll publication
and the queue races.

## Live sidebar counts (VAS-1458, 2026-12-22)

VAS-1352 FR-012 uses the existing workspaces WebSocket. Accepted worker
results and coordinator refreshes notify subscribers by workspace ID through
a bounded broadcast. Each stream subscribes before reading its initial list,
then reads the latest cached counts only for members of that list. Archive
moves transfer the row and its cached counts. No subscriber runs Git.

To diagnose a delay, first check whether the turn produced an accepted
publication. A superseded scan cannot publish. Then inspect the active or
archived stream for a JSON Patch at `/summary_stats/{workspace_id}`. This
patch carries the file and line counts, freshness and a revision. The
sidebar keeps approval, PR and poller data from HTTP.

`useWorkspaces` reads both lists on initialization and polls every 60 seconds
to recover missed updates. Focus and explicit invalidation can refresh sooner.
Compare `stats_revision` for the same workspace within one `stats_epoch` only.
A coordinator restart changes the epoch. This lets a fresh push beat a delayed
response from the previous process even when its counter starts lower.

## Contributed by

- vk/78a5-analyze-and-redu
- vk/b923-workspaces-loadi
- vk/2b38-vas-1140-seriali
- vk/86c6-vas-1352-event-d
- vk/bf7d-worker-computes
- VAS-1458 (`vk/72af-push-workspace-s`)
