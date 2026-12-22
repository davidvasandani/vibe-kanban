# Contract

POST /api/workspaces/summaries adds numeric stats_revision to each row.
The existing workspace JSON Patch stream initializes summary_stats and
upserts /summary_stats/{workspace_id} with stats_revision, stats_stale,
files_changed, lines_added and lines_removed. Removal drops the projection.
Pushed counts win only when newer than the matching HTTP row or when that row is absent. Missing enrichment leaves
the workspace usable. An older server can still serve the original snapshots.

The HTTP response and initial stream patch also carry stats_epoch, a UUID
for the coordinator instance. Compare revisions only within one epoch.
A new stream takes precedence over requests still in flight from a previous
instance. A successful poll started after reconnect can also restore HTTP
counts from a server without this extension.
