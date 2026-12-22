# VAS-1460 — Memory-aware placement for heavy workspaces

## Problem

The cluster scheduler (`crates/services/src/services/cluster/scheduler.rs`)
ranks eligible workers only by `load_1m`, `active_execution_count`, and an
`admission_refusing` penalty. Placement happens when a workspace is created,
before any build starts, so live load says nothing about what the workspace
will need. Two Vibe Kanban Rust workspaces were placed on think5 (15 GiB)
within a minute of each other on 2026-12-21. One build alone fills most of
that node.

Findings from the code:

- `ResourceSnapshot` reports `available_memory_bytes` and
  `memory_pressure_full_avg60`, but not total memory, and `score()` uses
  neither.
- `workspaces.placement_constraints` exists (JSON, nullable). `reserve()`
  takes it as an argument, but every caller passes `None`.
- **Labels never reach the coordinator.** `crates/worker/src/server.rs`
  builds `WorkerRegistration { labels: BTreeMap::new(), .. }`. The worker
  never reads `VK_WORKER_LABEL_*`, so homelab's
  `VK_WORKER_LABEL_COMPUTE=think-cluster` is dropped. The coordinator side
  (`registry.rs`) already stores `registration.labels`.
- Two placements that run at the same time can both read the same state
  before either reserves. The issue's incident was about a minute apart, so
  the DB-visible reservation is enough for that case. Simultaneous creates
  still need a lock.

## Design

### 1. Protocol: total memory

- Add `ResourceSnapshot.total_memory_bytes: Option<u64>` with
  `#[serde(default)]`. Older workers deserialize as `None`, meaning
  "unknown", not zero.
- The worker reads `MemTotal:` from `/proc/meminfo`. If it cannot be read,
  it reports `None`.
- The coordinator stores the snapshot as JSON in `worker_nodes.resource_snapshot`
  (it is already stored whole), so no DB change is needed. A `null` or missing
  value means unknown.

### 2. Worker labels

- The worker collects every env var `VK_WORKER_LABEL_<KEY>=<value>` into
  `labels[<key lowercased>] = value`. Empty values are skipped.
- `registry.rs` already persists `registration.labels`, and heartbeats keep
  them. A unit test covers the env parsing.

### 3. Resource class per repo

- Migration: `repos.resource_class TEXT NOT NULL DEFAULT 'normal'
  CHECK (resource_class IN ('normal','heavy'))` and
  `repos.expected_peak_memory_bytes INTEGER NULL` (only meaningful for heavy).
- `Repo` gets `resource_class: RepoResourceClass` (enum, ts-rs exported) and
  `expected_peak_memory_bytes: Option<i64>`. `UpdateRepo` gets the matching
  optional fields. The update path validates that a peak is positive.
- Default heavy peak when none is set: 10 GiB (`DEFAULT_HEAVY_PEAK_BYTES`).
- **Workspace demand** = max over its repos. It is heavy if any repo is
  heavy, and its peak is the max over the heavy repos' peaks.
- At creation it is persisted in `placement_constraints` as
  `{"resource_class":"heavy","expected_peak_memory_bytes":10737418240}`, or
  `{"resource_class":"normal"}`.
- Editable in:
  - **UI:** Settings → Repos, with a class select and a peak in GiB.
  - **MCP:** `get_repo` shows both fields. A new `update_repo_resource_class`
    tool sets them.
  - **REST:** existing `PUT /api/repos/{id}`.

### 4. Scheduler

New API: `WorkerScheduler::place(workers, executor_profile, requested,
demand: &PlacementDemand, heavy_load: &HashMap<Uuid, u32>, now) ->
Result<PlacementDecision { worker, reason }>`. `select()` stays as a wrapper
for normal demand, so existing callers and tests keep their behaviour.

- **Manual request:** unchanged. Affinity overrides and is checked only for
  eligibility. Reason: `manual worker selection`.
- **Normal demand:** the score is exactly today's: weighted load plus
  executions plus the refusal penalty. Reason:
  `automatic scheduler selection`.
- **Heavy demand**, with `n` = heavy workspaces already on the worker that
  were active in the last 2 h, `P` = the expected peak, and `T` = total
  memory:
  - **Fits** when `(n + 1) × P ≤ 0.70 × T`. If `T` is unknown, the worker
    always fits: there is no admission check, and it is never treated as
    zero.
  - **Headroom after placement** = `0.70 × T − (n + 1) × P`. When
    `available_memory_bytes` is known and non-zero, it is capped by
    `available − P`. With `T` unknown, it uses `available − P` alone, or 0 if
    neither is known.
  - **Score** = base score − `memory_weight × headroom_GiB` +
    `memory_pressure_full_avg60` (percent, as a point penalty) + refusal
    penalty. Lower wins, with ties broken by worker id. The memory term is
    what makes heavy work prefer big-memory nodes even when a small node is
    idle.
  - **Selection:** the lowest score among eligible workers that fit. If none
    fits, placement still succeeds. It takes the eligible worker with the
    largest headroom, then the largest known total memory, then the best
    score. The reason says `no worker had heavy headroom; placed on largest
    (<host>)`.
  - **Reason when one fits:** `heavy workspace (peak X GiB): <host> had the
    most memory headroom (Y GiB after placement, n heavy already)`.
- Weight `memory` is added to `SchedulingWeights` (default 1.0 per GiB) and
  set by env `VK_CLUSTER_MEMORY_WEIGHT`. The budget fraction (0.70), activity
  window (2 h) and default peak are constants.

### 5. Heavy activity counts

`WorkspacePlacement::heavy_counts_by_worker(pool, since, exclude)` counts, per
worker, the non-archived workspaces that meet all of these:

- `placement_constraints.resource_class = 'heavy'`;
- placement state is reserved, provisioning, or ready;
- the workspace was placed after `since`, has a running execution, or has an
  execution started or completed after `since`.

It uses a plain `sqlx::query`, not a macro.

### 6. Call sites

- **`create.rs`:**
  - compute demand from the repos;
  - take a process-wide placement mutex;
  - fetch workers and heavy counts;
  - call `place`;
  - reserve with constraints and the decision's reason;
  - release the mutex.
- **`affinity.rs` automatic re-placement:**
  - demand comes from the stored `placement_constraints`, falling back to the
    repos;
  - exclude the workspace itself from the counts;
  - record the decision's reason in `reassign`.

### 7. Visibility

`GET /api/workspaces/{id}/placement` already returns `placement_reason` and
`placement_constraints`. The server-affinity panel shows the resource class,
with the peak when heavy, and the placement reason.

## Non-goals

- Live memory accounting per execution.
- Refusing placement.
- Moving workspaces that are already placed.

## Rollout

- Deploy. Then mark the `vibe-kanban` repo heavy through UI, MCP, or API,
  with a 10 GiB peak.
- Workers report `total_memory_bytes` and labels after their next restart.
  Until then, heavy admission is skipped for them, but the memory score still
  uses available memory.
