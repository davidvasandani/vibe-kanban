# Data model: VAS-1460

## repos (migration `20261222000000_repo_resource_class.sql`)

| column | type | notes |
|---|---|---|
| resource_class | TEXT NOT NULL DEFAULT 'normal' CHECK IN ('normal','heavy') | `RepoResourceClass` |
| expected_peak_memory_bytes | INTEGER NULL | > 0 when set; used only when heavy; default 10 GiB |

## workspaces.placement_constraints (existing JSON column)

```json
{ "resource_class": "heavy", "expected_peak_memory_bytes": 10737418240 }
{ "resource_class": "normal" }
```

- Written at reserve time.
- `NULL` on workspaces placed before this change. Those are read as normal.

## ResourceSnapshot (protocol and `worker_nodes.resource_snapshot` JSON)

Adds `total_memory_bytes: Option<u64>`. Missing or `null` means unknown.

## WorkerRegistration.labels

Already exists. It is now filled from `VK_WORKER_LABEL_*`.

## In-memory types (services)

- `PlacementDemand { Normal, Heavy { peak_bytes: u64 } }`.
- `PlacementDecision<'a> { worker: &'a WorkerNode, reason: String }`.
