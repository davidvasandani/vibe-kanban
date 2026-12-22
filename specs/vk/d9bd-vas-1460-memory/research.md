# Research: VAS-1460

## R1: Where to store a repo's resource class

- **Decision:** two columns on `repos`, managed like `local_pipeline_artifacts`
  (migration, `UpdateRepo`, settings UI).
- **Alternatives:**
  - A separate table: needs its own CRUD, and the UI could not edit it
    through the existing repo update.
  - The JSON `config`: no typed validation.
- **Rejected because:** both add plumbing that the existing pattern
  already covers (principle III).

## R2: Heavy count source

- **Decision:** count from the DB at placement time. Count heavy-constraint
  workspaces on each worker that were placed, or had execution activity,
  within 2 h.
- **Rejected:** live worker memory alone. Placement precedes the build, so
  two back-to-back creates both see an idle node. That is exactly the
  incident.

## R3: Concurrency

- **Decision:** a process-wide `tokio::sync::Mutex<()>` around count, select,
  and reserve in `create.rs`.
- **Why:** SQLite has a single writer and there is one coordinator, so an
  in-process lock is enough. It is held only across three short DB calls.

## R4: Labels not reaching the coordinator

- **Finding:** `crates/worker/src/server.rs` registers with
  `labels: BTreeMap::new()`. The worker reads no label env at all. The
  coordinator (`registry.rs`) already persists `registration.labels`.
- **Decision:** parse `VK_WORKER_LABEL_<KEY>` and lowercase the key. No
  follow-up issue is needed.

## R5: Score shape for heavy demand

- **Decision:**
  `score = load_w×load + exec_w×execs + refusal_penalty − mem_w×headroom_GiB + pressure_pct`.
- **Worked example:** think1 (load 4, 3 executions, 63 GiB) and think5
  (load 0.1, idle, 15 GiB), with a 10 GiB peak.
  - think1's headroom is 34.1 GiB, so its score is −27.
  - think5's headroom is 0.5 GiB, so its score is −0.4.
  - think1 wins, which is the required behaviour.
  - A second heavy workspace does not fit on think5, since 2×10 > 10.5. It
    goes to think1, with a headroom of 24.1.
