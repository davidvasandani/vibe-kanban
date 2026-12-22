---
description: "Tasks for VAS-1460: memory-aware placement"
---

# Tasks: Memory-aware placement for heavy workspaces

**Input:** `specs/vk/d9bd-vas-1460-memory/`, which holds plan.md, spec.md,
research.md, data-model.md, and contracts/placement.md.

**Tests:** these are required. The issue lists the scheduler acceptance
tests.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Foundation (blocking)

- [x] T001 [P] Add `total_memory_bytes: Option<u64>` with serde default to
  `ResourceSnapshot`, plus a test that an older payload deserializes as
  `None`. Files:
  - `crates/cluster-protocol/src/lib.rs`
- [x] T002 [P] Add the migration for `repos.resource_class` and
  `expected_peak_memory_bytes`. Files:
  - `crates/db/migrations/20261222000000_repo_resource_class.sql`
- [x] T003 Add the `RepoResourceClass` enum, the Repo fields, the `UpdateRepo`
  fields with validation, and the updated macro queries. Files:
  - `crates/db/src/models/repo.rs`
  - `crates/db/src/models/workspace_repo.rs`
- [x] T004 Regenerate the SQLx offline cache with `pnpm run prepare-db`.
  Files:
  - `crates/db/.sqlx/`
- [x] T005 Add `PlacementDemand`: `from_repos`, `to_constraints`,
  `from_constraints`, the constants, and unit tests. Files:
  - `crates/services/src/services/cluster/demand.rs`
  - `crates/services/src/services/cluster/mod.rs`

## Phase 2: US1 and US2, scheduler (P1)

- [x] T006 [US1] Add `SchedulingWeights.memory` and the env var
  `VK_CLUSTER_MEMORY_WEIGHT`, with a config test. Files:
  - `crates/services/src/services/cluster/config.rs`
- [x] T007 [US1][US2] Add `place()` and `PlacementDecision`, covering the
  heavy fit, headroom score, fallback, and reasons. `select()` becomes a
  wrapper. Files:
  - `crates/services/src/services/cluster/scheduler.rs`
- [x] T008 [US1][US2] Add these scheduler tests:
  - two heavy workspaces in a row on think1 and think5;
  - normal placement unchanged;
  - no worker fits, so the largest one is chosen and the reason says so;
  - unknown total memory is not treated as zero;
  - a manual choice overrides;
  - a refusing worker is ranked last for heavy work.

  Files:
  - `crates/services/src/services/cluster/scheduler.rs`
- [x] T009 [P] [US1] Add `WorkspacePlacement::heavy_counts_by_worker`, with a
  DB test covering the window, archived workspaces, and exclusion. Files:
  - `crates/db/src/models/workspace.rs`

## Phase 3: US1, wiring

- [x] T010 [US1] Add the process-wide `PLACEMENT_LOCK`. Files:
  - `crates/services/src/services/cluster/mod.rs` (or `scheduler.rs`)
- [x] T011 [US1] In the create path, derive demand, then under the lock
  count, place, and reserve with the constraints and reason. Files:
  - `crates/server/src/routes/workspaces/create.rs`
- [x] T012 [US1] Make automatic affinity reselection use `place()`, with the
  stored or derived demand and this workspace excluded, and pass the reason
  to `reassign`. Files:
  - `crates/server/src/routes/workspaces/affinity.rs`

## Phase 4: US5, worker reporting (P3)

- [x] T013 [P] [US5] Make the worker report `MemTotal`, add the pure
  `parse_meminfo_kib` and `worker_labels(vars)` functions with tests, and
  have registration use the labels. Files:
  - `crates/worker/src/server.rs`
- [x] T014 Update every other place that builds `ResourceSnapshot`, as found
  by grep. Files:
  - `crates/services/src/services/cluster/registry.rs`
  - others

## Phase 5: US3, declaring a class (P2)

- [x] T015 [P] [US3] Show the class in `get_repo` and add a new
  `update_repo_resource_class` tool. Files:
  - `crates/mcp/src/task_server/tools/repos.rs`
- [x] T016 [US3] Export `RepoResourceClass` and regenerate the shared types.
  Files:
  - `crates/server/src/bin/generate_types.rs`
  - `shared/types.ts`
- [x] T017 [US3] Add the resource class select and peak GiB input to repo
  settings, and add the i18n strings. Files:
  - `packages/web-core/src/shared/dialogs/settings/settings/ReposSettingsSection.tsx`
  - locale files

## Phase 6: US4, visibility (P2)

- [x] T018 [P] [US4] Add `describePlacementConstraints` to parse the
  constraints, with a vitest. Files:
  - `packages/web-core/src/shared/lib/workspacePlacement.ts`
  - its `.test.ts`
- [x] T019 [US4] Show the class and the placement reason in the affinity
  panel. Files:
  - `packages/web-core/src/pages/workspaces/ServerAffinitySectionContainer.tsx`
  - locale files

## Phase 7: Polish and verification

- [x] T020 Run `cargo test` for cluster-protocol, db (placement and repo),
  services (cluster), worker (server), and server (create and affinity).
- [x] T021 Run `pnpm run check`, `pnpm run lint`, `pnpm run format`, and
  `pnpm run generate-types:check`.
- [x] T022 Document `VK_CLUSTER_MEMORY_WEIGHT`, the resource class, and
  `VK_WORKER_LABEL_*` wherever the existing cluster env vars are documented.
  Files: `docs/` and `crates/*/AGENTS.md`, if the vars are documented there.
  Outcome: no in-repo docs cover cluster env vars (homelab owns them). The new
  MCP tool is documented in `docs/integrations/vibe-kanban-mcp-server.mdx`.

## Dependencies

- T001 comes before T007, T013, and T014.
- The schema chain runs in order: T002, then T003, then T004.
- T003 comes before T005, T015, and T016.
- T005 comes before T007, T011, and T012.
- T007 and T009 both come before T011 and T012.
- T016 comes before T017 and T019.
- The rest of the tasks marked [P] touch independent files.
