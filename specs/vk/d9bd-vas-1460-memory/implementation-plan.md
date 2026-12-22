# Implementation plan — VAS-1460

Order follows dependencies. Steps marked (P) can run in parallel with the
step before them.

1. **Protocol.** Add `total_memory_bytes: Option<u64>` (with serde default)
   to `cluster_protocol::ResourceSnapshot`, and update every place that
   builds the struct: worker `resource_snapshot`, `registry.rs` tests, and
   others found with grep. Add a round-trip test showing that an older
   snapshot without the field deserializes as `None`.
2. **Worker memory and labels.**
   - `resource_snapshot` reads `MemTotal`. Factor the meminfo parsing into a
     pure function and test it.
   - Add `worker_labels(vars: impl Iterator<(String, String)>)` that maps
     `VK_WORKER_LABEL_<KEY>` to a lowercased key and skips empty values.
     Registration uses `worker_labels(std::env::vars())`, and the function
     gets unit tests.
3. **DB migration and Repo model.**
   - Add the `resource_class` and `expected_peak_memory_bytes` columns.
   - Add a `RepoResourceClass` enum (`normal`/`heavy`; sqlx `Type` as TEXT,
     serde lowercase, ts-rs).
   - Update every `query_as!` in `repo.rs` and `workspace_repo.rs` that
     selects Repo columns.
   - Extend `UpdateRepo` and `Repo::update`.
   - Run `pnpm run prepare-db`.
4. **Demand model** (services `cluster::demand` or in `scheduler.rs`).
   - Add `PlacementDemand { Normal | Heavy { peak_bytes } }`, with:
     - `from_repos`;
     - `to_constraints_json`;
     - `from_constraints_json`.
   - Constants:
     - `DEFAULT_HEAVY_PEAK_BYTES = 10 GiB`;
     - `HEAVY_MEMORY_BUDGET_FRACTION = 0.7`;
     - `HEAVY_ACTIVITY_WINDOW = 2h`.
   - Unit tests.
5. **Scheduler.**
   - Add `SchedulingWeights.memory` and the env var `VK_CLUSTER_MEMORY_WEIGHT`.
   - Add `place()` returning `PlacementDecision`. `select()` delegates to it
     with normal demand.
   - Add the heavy fit, headroom, score, and fallback rules from the
     technical spec.
   - Tests:
     - two heavy workspaces in a row (think1 at 63 GiB and busy, think5 at
       15 GiB and idle);
     - normal behaviour is unchanged;
     - no node fits, so the scheduler falls back to the largest node and
       gives a reason;
     - unknown total memory skips the admission check;
     - manual requests still override;
     - a refusing worker is still ranked last.
6. **DB heavy count query** (P with 5). Add
   `WorkspacePlacement::heavy_counts_by_worker(pool, since, exclude) ->
   HashMap<Uuid, u32>` as a plain `sqlx::query`, with a DB test that covers
   the activity window and exclusion.
7. **Create path.**
   - Compute demand from the repos before placement.
   - Add a static `tokio::sync::Mutex` placement lock around fetch, count,
     place, and reserve.
   - Reserve with the constraints JSON and the decision's reason.
8. **Affinity path.** For automatic re-placement:
   - demand comes from the stored constraints, falling back to the repos;
   - the counts exclude this workspace;
   - the reason passes to `reassign`.
9. **MCP.**
   - `get_repo` shows `resource_class` and `expected_peak_memory_gib`.
   - Add a new `update_repo_resource_class` tool with `repo_id`, `class`, and
     an optional `expected_peak_memory_gib`.
10. **Types.** Run `pnpm run generate-types`.
11. **Frontend.**
    - `ReposSettingsSection`: add a resource class select and a peak GiB
      input, shown when heavy.
    - `ServerAffinitySectionContainer`: show class and peak, and the
      placement reason.
    - Add i18n strings. Check whether other locales need the keys.
    - Add a small vitest for constraint parsing.
12. **Verification.** Run:
    - `cargo test -p services -p db -p worker -p cluster-protocol`, filtered;
    - `pnpm run check`;
    - `pnpm run lint`;
    - `pnpm run format`.
