# Memory-aware placement: heavy workspaces, worker memory and labels

How the cluster scheduler keeps memory-hungry workspaces (large Rust builds)
apart, and the traps found while building it.

## Model

- **Demand is declared, not measured.**
  - Placement runs at workspace creation, before any build, so live load
    cannot predict need.
  - `repos.resource_class` is `normal` or `heavy`, and
    `repos.expected_peak_memory_bytes` is optional (default 10 GiB).
  - A workspace's demand is the max over its repos (`cluster::demand`). It is
    persisted in `workspaces.placement_constraints` (for example
    `{"resource_class":"heavy","expected_peak_memory_bytes":…}`), so the
    placement view shows what the scheduler saw.
- **Fit.** A heavy workspace fits a worker when
  `(heavy already there + 1) × peak ≤ 70% × total_memory_bytes`.
  - **Score:** the normal score − `VK_CLUSTER_MEMORY_WEIGHT` × headroom GiB +
    memory PSI. Headroom is the budget headroom, capped by `available − peak`.
  - **Normal demand** is scored exactly as before.
  - **Manual affinity** overrides everything.
- **Never refuse.**
  - If nothing fits, choose by the most headroom, then the largest total,
    then the normal score, then the id, and say so in `placement_reason`.
  - Admission-refusing workers are set aside before the memory ranking
    whenever an accepting worker exists. Otherwise a refusing node wins
    because it alone has headroom.
- **Unknown is not zero.**
  - `ResourceSnapshot.total_memory_bytes` is `Option` with a serde default,
    and a reported 0 is also read as unknown.
  - Unknown total memory skips the fit check, and the reason says so rather
    than printing a number.

## Counting heavy load: DB, not metrics

`WorkspacePlacement::heavy_counts_by_worker` counts heavy workspaces on each
worker in two cases.

1. **Assigned to the worker** in `reserved`, `provisioning` or `ready`, and
   active in the last 2 h. Active means it was placed in the window, has a
   running or indeterminate execution, or had an execution start or end in
   the window.
2. **Targeted by a claimed `workspace_affinity_operations` row.**
   - The claim stores `placement_constraints` and `placement_reason`, so a
     workspace that predates this feature still counts in flight, and a
     resumed move commits its original reason.
   - Claims that the affinity route would expire as abandoned are skipped.
     The rule is shared through `AFFINITY_CLAIM_ABANDONED_MINUTES`.
   - Restart migrations still waiting for recovery always count.

Two rules hold this together:

- Timestamps are compared with `julianday()`. Stored values use
  `datetime()` text, while bound chrono values are RFC 3339.
- `PLACEMENT_LOCK` is a process-wide `tokio::sync::Mutex`.
  - Creation holds it across count, select and reserve.
  - An affinity move holds it from count through `claim_operation`, then
    drops it before teardown and dispatch.
- Leases are judged with a fresh `Utc::now()` taken after those reads.

## Worker labels were never sent

Before VAS-1460 the worker registered with `labels: BTreeMap::new()`. The
coordinator already stored labels, but none ever arrived, so homelab's
`VK_WORKER_LABEL_COMPUTE` never showed up.

The worker now maps `VK_WORKER_LABEL_<KEY>` to a lowercase `<key>`. It reads
`vars_os()`, because `std::env::vars()` panics on any non-Unicode variable and
would take registration down with it.

## Gotchas

- **Repo update races.**
  - `Repo::update` reads `existing` and then writes every column. The two
    resource fields are resolved inside the `UPDATE` (`COALESCE` /
    `CASE WHEN set_peak`), so an omitted field cannot revert a concurrent
    change.
  - The older fields still use the snapshot; a follow-up issue covers them.
  - The settings form sends only the fields edited in it, measured against a
    baseline that is refreshed on clean refetches.
- **Version skew.**
  - `Repo` deserializes the new fields with `#[serde(default)]`, because an
    MCP client can talk to an older backend.
  - `update_repo_resource_class` and the settings form read the saved class
    back, and fail if a pre-feature backend silently ignored it.
- **sqlx-cli in VK workers.**
  - The globally installed `cargo sqlx` has no SQLite driver. Install a
    private one: `cargo install sqlx-cli --no-default-features --features
    sqlite,postgres --root /tmp/…`.
  - Run `cargo-sqlx sqlx prepare` with `CARGO=$(which cargo)`: the rustup
    proxy honours `rust-toolchain.toml`, while `rustup which cargo` resolves
    to stable.
  - Use a local `CARGO_TARGET_DIR`. The NFS `target/` produced SIGBUS in
    rustc and lld.
  - Use `CARGO_PROFILE_*_DEBUG=0` and `CARGO_INCREMENTAL=0`. One full debug
    target filled a worker's 117 GB root disk (36 GB). Delete it afterwards.

## Rollout

After deploy:

- Mark `vibe-kanban` and other large Rust repos heavy, through
  `update_repo_resource_class` or Settings → Repos.
- Workers report total memory and labels after their next restart. Until
  then they are "unknown".

## Contributed by

- `vk/d9bd-vas-1460-memory` (VAS-1460)
