# VAS-1352 technical spec: event-driven, demand-driven workspace diff stats

## Problem
`POST /api/workspaces/summaries` recomputes per-workspace diff stats (`git status` + diff) on a
time-based cache (Running 30s / Idle 5m / Archived 1h), polled every 15s per visible tab. On NFS
this is >99% wasted work (see issue: ~670 status spawns / 10 min vs ~9 workspaces that changed).

## Design (this change)
Make the cache change-driven and the request path non-blocking.

### 1. `DiffStatsCache` state (`crates/services/src/services/workspace_diff_stats.rs`)
Per-slot metadata, in a sync mutex readable while a leader computes:
- `dirty: bool` — set by `invalidate`/`mark_dirty`; cleared when a compute publishes at the current generation.
- `fingerprint: Option<Fingerprint>` — captured *before* each compute; stored on publish.
- `last_viewed: Option<Instant>` — set by `touch_viewed` (summaries request, diff-stream open).
- `last_fp_check: Option<Instant>`, `last_full_at` (= entry `computed_at`).
- `last_known` stays (display fallback).

New non-blocking API:
- `snapshot(id) -> Snapshot { stats: Option<DiffStats>, stale: bool }`: never awaits git/locks held by leaders.
  `stale` = dirty, never computed, or a refresh is in flight.
- `store(id, outcome, fingerprint)`: write-through (diff stream opens, worker-shipped stats). Respects generation.
- `mark_dirty_many(ids)`.
- `refresh_decision(id, ctx, now) -> Option<Priority>` (pure; unit-tested) implementing the policy below.

### 2. Refresh policy (pure function `decide`)
Inputs: dirty, visible (last_viewed ≤ 2 min), running, age since last full, age since last fingerprint check,
active (activity ≤ 14d), never-computed.
- Not active (>14d idle) or no container: never.
- never-computed / dirty + visible → `VisibleDirty` (now).
- running + visible: at most every 30s, and only if fingerprint changed (cheap check); else nothing (exit event
  marks dirty and triggers the final recompute).
- dirty + not visible → `Dirty` (background).
- visible, clean: fingerprint check every 2 min → recompute only if changed (`VisibleRunning` if running else `VisibleDirty`).
- not visible, clean: fingerprint check hourly.
- Safety TTL: full recompute at most every 6h for active non-archived workspaces → `SafetyTtl`.
- Archived: only dirty/never-computed/6h TTL, same rules.

Priority order: `VisibleRunning` > `VisibleDirty` > `Dirty` > `SafetyTtl` (+ `FingerprintCheck` rides with its tier).

### 3. Refresh queue
One process-wide scheduler (`DiffStatsRefresher`) inside the cache module:
- single-flight per workspace (existing slot lock), de-duplicated queue entries (upgrade priority only).
- `COORDINATOR_REFRESH_CONCURRENCY = 2` (replaces 4 for this path; `BULK_DIFF_STATS_CONCURRENCY` stays for the legacy `get_*` API).
- Priorities below `VisibleDirty` are deferred while IO PSI `some avg10` > 20% (read `/proc/pressure/io`, absent → not high).
- Request path only *enqueues*; it never awaits git.

### 4. Fingerprint (`crates/services/src/services/workspace_fingerprint.rs`)
For each repo worktree: resolve `.git` (file `gitdir: …` or dir); stat `index`, `HEAD`, the branch ref (loose
file under common dir `refs/heads/…`, plus `packed-refs`), and worktree root dir: (mtime_ns, size) each. ~5 ms over NFS.
Missing files are recorded as `None` (stable). Pure compare of two fingerprints; tested with a temp git repo.

### 5. Event invalidation (`mark_dirty`)
- Execution process exit: already hooked (local exit monitor and remote finalize) → now sets dirty + enqueues.
- Execution process start (`start_execution_admitted` path), any run reason.
- VK git ops in `routes/workspaces/git.rs`: merge, push, force-push, change_target_branch, rename_branch, rebase,
  abort/continue conflicts, plus PR merge; archive/unarchive in `core.rs`.
- Target ref moved: where VK fetches/updates `origin/<target>` (and `change_target_branch`), mark every workspace
  whose `workspace_repos.target_branch` matches that repo+target dirty.
- Diff stream open: `touch_viewed` + `store` of the stats computed for the stream.

### 6. `/summaries`
- Records `touch_viewed` for each returned workspace (active scope only gets visible semantics; archived too).
- Returns cached stats immediately via `snapshot`, enqueues refreshes per `decide`, no `get_within`/3s budget.
- New field `stats_stale: bool` (ts-rs type regen via `pnpm run generate-types`).
- Idle-skip (14d) retained.

### 7. Frontend (`useWorkspaces.ts`)
`refetchInterval` becomes a function: 60s fallback; 2s while any returned summary has `stats_stale` (bounded:
stops after 10 consecutive stale polls → back to 60s to avoid a permanent fast loop if a compute keeps failing).
Focus refetch unchanged.

## Not in this change (follow-ups, called out in PR)
- Worker-computed stats shipped with execution completion (needs worker protocol change).
- Websocket push of summary updates (replaced by the 2s short poll while stale; same ≤5s latency target).
- `core.untrackedCache` measurement on sg-monorepo (requires think2 measurement; left as a documented
  experiment, no config change).
- eBPF acceptance measurement and Caddy p50 verification (deployment-time).

## Tests
- Pure `decide` table tests (visible/running/30s throttle/fingerprint unchanged → no recompute/safety TTL/PSI defer).
- Cache: event invalidation (exit/git op/target move) marks dirty; `store` honours generation; `snapshot` never blocks while a leader holds the slot; fingerprint-unchanged entry not recomputed; running+visible recomputed ≤ once per 30s (paused time).
- Fingerprint: changes on commit, index touch, untracked file add (root mtime), unchanged otherwise.
- Route: handler returns without computing (compute counter stays 0 with a hung compute).

## Risks
- `Instant`-based state resets on restart → all workspaces are "never computed": first request enqueues visible ones
  only; non-visible are staggered under the dirty/safety priorities with PSI gate (no thundering herd: scheduler concurrency 2).
- Out-of-band in-place edits: caught by 6h safety TTL or open (documented limitation).
