# Contracts: VAS-1460

## REST

- `PUT /api/repos/{id}` (existing) accepts these optional fields:
  - `resource_class`: `"normal" | "heavy"`;
  - `expected_peak_memory_bytes`: `number | null`.
- A peak of 0 or less returns 400.
- `GET /api/repos/{id}` and the repo listing return both fields.
- `GET /api/workspaces/{id}/placement` (existing) has the shape it had
  before. `placement_constraints` now holds the demand JSON, and
  `placement_reason` holds the decision text.

## Placement reason strings

| Case | Reason |
|---|---|
| Manual | `manual worker selection` (unchanged) |
| Normal automatic | `automatic scheduler selection` (unchanged) |
| Heavy, fits | `heavy workspace (peak {P} GiB): placed on {host}, the best memory-weighted score among workers within the heavy memory budget ({H} GiB headroom after placement or "no memory reading", {T} GiB total or "total memory unknown, budget check skipped", {n} heavy already)` |
| Heavy, none fits | `no worker had heavy headroom; placed on {host}, the least over-committed ({H} GiB headroom after placement, {T} GiB total, {n} heavy already, peak {P} GiB)` |

When total memory is unknown, `{T}` reads `unknown`.

When accepting workers exist, workers refusing admission are left out of the
heavy ranking. In that case the no-fit reason starts with `no accepting worker
had heavy headroom`. If a refusing worker had headroom, it adds `(workers
refusing admission were skipped)`.

## MCP

- `get_repo` adds:
  - `resource_class`;
  - `expected_peak_memory_gib` (a number or null).
- `update_repo_resource_class` (new) takes:
  - `repo_id` (UUID);
  - `resource_class` (`"normal" | "heavy"`);
  - `expected_peak_memory_gib` (an optional number; null clears it).
- It returns `{ success, repo_id, resource_class, expected_peak_memory_gib }`.

## Worker env

`VK_WORKER_LABEL_<KEY>=<value>` becomes `labels["<key lowercased>"] = value`.
Empty values are ignored.
