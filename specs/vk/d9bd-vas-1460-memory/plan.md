# Implementation Plan: Memory-aware placement for heavy workspaces

**Feature dir:** `specs/vk/d9bd-vas-1460-memory/` | **Date:** 2026-12-22 |
**Spec:** [spec.md](spec.md)

## Summary

Heavy work is placed by declared demand:

1. A per-repo **resource class** decides the workspace's demand. It is
   persisted in the existing `workspaces.placement_constraints`.
2. `WorkerScheduler` gets a heavy-aware `place()`:
   - a fit check against 70% of the worker's total memory;
   - a headroom term and a memory-pressure term in the score;
   - a never-refuse fallback;
   - a recorded reason.
3. Workers report `total_memory_bytes` and forward `VK_WORKER_LABEL_*` labels.
4. The UI shows the class and the reason.

Normal placement is unchanged.

## Technical Context

- **Language/Version:** Rust (workspace toolchain), and TypeScript/React
  (web-core).
- **Primary Dependencies:** sqlx (SQLite), serde, ts-rs, rmcp (MCP), and
  React Query in the UI.
- **Storage:** SQLite, with one migration adding two columns to `repos`.
  `workspaces.placement_constraints` already exists.
- **Testing:**
  - `cargo test` unit tests in `scheduler.rs`, `worker/src/server.rs`,
    `cluster-protocol`, and `db` (sqlx test DB);
  - vitest for the frontend parsing helper.
- **Target Platform:** the Linux coordinator and workers (NixOS homelab).
- **Constraints:**
  - Workers and coordinator deploy independently, so the protocol change
    must be backward compatible (`#[serde(default)]`).
  - No hand-rolled transactions (LXII).
- **Scale/Scope:** 4 workers and tens of active workspaces. The per-placement
  count query is trivially cheap.

## Constitution Check

| Principle | How this plan honors it |
|---|---|
| II Test the contract | Scheduler acceptance tests come straight from the issue. Also tests for the DB count, label parsing, and protocol compatibility. |
| III/VI Reuse | Extends `WorkerScheduler`, `placement_constraints`, the `UpdateRepo` flow, `registry.rs` label storage, and the existing MCP repo tools. No new service. |
| XVIII/XXII Affinity | Manual selection still overrides. Sticky placements are not moved. Automatic affinity reselection reuses `place()` within the existing transition. |
| XIX Observability read-only | Inputs come from the heartbeat `resource_snapshot` (the evidence channel), not from `node-metrics`. |
| XXI One convention / failures say what failed | Demand derivation lives in one function, used by create and by affinity. Reasons name the host and the resource numbers. |
| XII / LXIII Concurrent placement | A process-wide async mutex covers count, select, and reserve in `create.rs`. It is not held across dispatch. |
| LXII SQLite hygiene | Plain reads plus the existing compare-and-set `reserve`. |
| LXIII (new) | Soft rules never refuse. Unknown is not zero. Reasons are recorded and shown. |

Result: **PASS**, with no violations to track.

## Project Structure

### Documentation

```text
specs/vk/d9bd-vas-1460-memory/
├── technical-spec.md  prior-knowledge.md  implementation-plan.md
├── spec.md  plan.md  research.md  data-model.md
├── contracts/placement.md
└── tasks.md
```

### Source Code (touched)

```text
crates/cluster-protocol/src/lib.rs               ResourceSnapshot.total_memory_bytes
crates/worker/src/server.rs                      MemTotal, worker_labels()
crates/db/migrations/20261222000000_repo_resource_class.sql
crates/db/src/models/repo.rs                     RepoResourceClass, fields, UpdateRepo
crates/db/src/models/workspace_repo.rs           Repo column lists in query_as!
crates/db/src/models/workspace.rs                WorkspacePlacement::heavy_counts_by_worker
crates/db/.sqlx/                                 regenerated (pnpm run prepare-db)
crates/services/src/services/cluster/demand.rs   PlacementDemand (new, small)
crates/services/src/services/cluster/scheduler.rs  place(), PlacementDecision, tests
crates/services/src/services/cluster/config.rs   SchedulingWeights.memory, VK_CLUSTER_MEMORY_WEIGHT
crates/services/src/services/cluster/mod.rs      re-exports, PLACEMENT_LOCK
crates/server/src/routes/workspaces/create.rs    demand + lock + place + reserve(constraints)
crates/server/src/routes/workspaces/affinity.rs  automatic reselection uses place()
crates/server/src/bin/generate_types.rs          export RepoResourceClass
crates/mcp/src/task_server/tools/repos.rs        get_repo fields, update_repo_resource_class
shared/types.ts                                  regenerated
packages/web-core/src/shared/dialogs/settings/settings/ReposSettingsSection.tsx
packages/web-core/src/pages/workspaces/ServerAffinitySectionContainer.tsx
packages/web-core/src/shared/lib/workspacePlacement.ts (+ .test.ts)  parse constraints
packages/web-core/src/i18n/locales/*/...         strings
```

**Structure decision:** the existing crates and the web-core package. No new
crate.

## Phases

1. **Foundation (blocking).**
   - The protocol field.
   - The migration and Repo model, then `prepare-db`.
   - The `PlacementDemand` type.
2. **Scheduler and data.** `place()` with its tests, and the heavy count
   query with its DB test. These can run in parallel.
3. **Wiring.** The create and affinity paths, the worker memory and labels,
   and MCP.
4. **Types and UI.** `generate-types`, settings, the affinity panel, and i18n.
5. **Verification.** Tests, `check`, `lint`, and `format`.

## Complexity Tracking

None.
