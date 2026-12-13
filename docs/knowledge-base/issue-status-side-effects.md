# Terminal-status side effects on the remote issue-update path

**Contributing tasks:** `2f63-auto-archive-wor`, `f464-vk-workspace-mgm`, `vk/88c5-marking-an-issue`, `VAS-892`, `VAS-910`

How the remote/cloud server reacts to an issue changing status — specifically the
"archive an issue's workspaces when it reaches a terminal status" behaviour — and
the conventions any similar status-triggered side effect must follow.

## Where it lives

`crates/remote/src/routes/issues.rs`. The single hook
`archive_workspaces_for_terminal_issue(conn, old_issue, new_issue)` is called from
**both** mutation paths, `update_issue` and `bulk_update_issues`, and nowhere
else. Both callers already:

1. `begin_tx` → `IssueRepository::update(&mut *tx, …)`
2. run the side-effect hook **on the same `&mut *tx`**
3. `get_txid(&mut *tx)` → `tx.commit()`

So the side effect commits atomically with the status write and is covered by the
one `txid` the client waits on over the ElectricSQL stream. This is the load-bearing
rule (constitution: "Remote mutations are transactional and txid-covered"): a
status-triggered side effect that opened its own transaction/pool connection could
land after the client already dropped optimistic state → visible flicker or a
missed update. Keep it on the caller's connection.

## The decision logic

- **Guard on actual change:** `if old_issue.status_id == new_issue.status_id { return Ok(()) }`.
  Issue updates frequently re-save unchanged status; don't re-run the effect.
- **Identify terminal statuses by name, case-insensitively.** `project_statuses`
  are per-project, user-customisable, and have **no** terminal/category column
  (see `db/project_statuses.rs`, `DEFAULT_STATUSES` — "Done"/"Cancelled" are just
  default names). The helper `terminal_status_name(&str) -> Option<&'static str>`
  returns the canonical label for "Done" and for "Cancelled"/"Canceled". Known
  limitation: a project that *renames* Done/Cancelled won't trigger — accepted,
  and identical to how the original Done-only hook behaved.
- **Persist the event first:** refresh `workspace_archive_events` for every linked
  workspace on a new terminal transition, including already-archived rows. Then
  **early-out on empty:** `WorkspaceRepository::list_active_by_issue_id` then
  return if empty; `archive_active_by_issue_id(issue_id)` flips `archived = TRUE`
  for that issue's active workspaces (both executor-generic → run in-tx).

## Warning vs. failure discipline (copy this for similar effects)

- A failure loading status / listing workspaces / performing the archive is
  `map_err`'d to a 500 → **fails the whole update transaction** (no partial state).
- A failure only while gathering *advisory* data (here: pull requests, to decide
  whether to log the "PRs not all merged" warning) uses `unwrap_or_else(Vec::new)`
  → **degrades to no-warning, never fails the request.**
- The unmerged-PR warning is **Done-only**: cancelled work is intentionally
  abandoned, so the warning would be noise. Note PRs are linked to issues, not
  reliably to individual workspaces (`pull_requests.workspace_id` isn't populated
  on creation), so the merge check is issue-level.

## Remote-to-local reconciliation

The remote transaction only archives the cloud `workspaces` row. A linked local
workspace lives in the host's SQLite database and must be reconciled separately.
`ProjectProvider` combines its remote workspace shape snapshot with the active and
archived workspace streams exposed by `WorkspaceContext`, then
`useRemoteLocalArchiveReconciliation` archives each local workspace that is still
active while its linked remote row is archived.

This is deliberately **level-triggered**, not tied to the status-change event. The
same comparison runs after Electric updates, fallback snapshots, reconnects, and
provider remounts, so temporary disconnection does not lose the side effect. It
uses `workspacesApi.archiveAutomatically(id)` and the dedicated local
`POST /api/workspaces/{id}/archive/automatic` endpoint. Explicit user archive
continues to use the manual update path. The reconciliation helper:

- selects unique `local_workspace_id` values from archived remote rows that still
  appear in the local active set;
- ignores unlinked or remote-only rows and local workspaces already archived;
- deduplicates requests while each local archive is in flight;
- isolates failures per workspace and allows a later snapshot to retry; and
- never auto-unarchives when a remote issue or workspace is reopened.

`ProjectProvider` can also be mounted by dialogs outside `WorkspaceProvider`, so it
must read `WorkspaceContext` as optional and skip reconciliation when local
workspace streams are unavailable. Do not replace that with the throwing
`useWorkspaceContext` hook unless every provider composition is changed first.

## Workspace drawer provider boundary

The workspace route mounts `LinkedIssueProvider` in `WorkspacesLayout`, not
`ProjectProvider`. A status update from the right drawer therefore used to archive
the remote record without moving the local workspace out of the active list.

`LinkedIssueProvider` now subscribes to `PROJECT_WORKSPACES_SHAPE` when signed in,
linked to an issue/project, and supplied with optional `WorkspaceContext`. It filters
remote rows by the displayed issue UUID, normalises the local active/archive lists,
and invokes the same `useRemoteLocalArchiveReconciliation` hook. This covers every
locally available workspace linked to that issue, including archived remote state
received on initial load or reconnect. It excludes unrelated issues and does not
add workspace hydration to the issue panel's loading gate.

Do not archive from the optimistically updated issue status: a rejected status
mutation must leave local workspaces active. Persisted remote workspace archive
flags are the reconciliation authority. The hook retries every 30 seconds while mounted as well as on subsequent
snapshots. This is UI-mounted reconciliation; it does
not discover new remote events when neither relevant provider is mounted. Once
an event has been recorded locally, the PR monitor retries it headlessly.

`LinkedIssueContext.test.tsx` exercises the rendered provider with the real archive
hook: delayed persisted state, optimistic rollback, initial snapshots, multiple
links, unrelated/already-archived workspaces, missing context/auth/identifiers,
in-flight deduplication, retries, and archive-only semantics.

Archived local workspaces enter the accelerated (1h) worktree-cleanup window vs.
the standard 72h — see `crates/db` cleanup queries.

## Not covered

- Un-archiving on reopen (terminal → non-terminal) — not implemented either side;
  reconciliation is intentionally archive-only.
- The local SQLite `Task` path (`crates/db`) has no equivalent hook; this
  behaviour is remote-only.

## Local automatic archive admission (VAS-892)

Remote archived=true is intent, not permission to tear down local resources.
The automatic endpoint reads current remote intent, then uses one SQLite UPDATE
to check local blockers and mark the workspace archived. Pinned workspaces,
running coding-agent executions in any session, running pollers, and wake-ups
with pending/dispatching delivery records block admission. Due-but-undelivered
wake-ups still block. Poller detection follows the ScriptRequest typ.poller
object predicate; plain background helpers and dev servers do not block.
Dropped history is not evidence that an agent or poller stopped.

Only a successful transition runs cleanup (preview revocation, helper stops,
archive scripts). A refusal returns blocked and leaves remote archived=true
pending. Do not restore remote archived=false just to reconcile refusal: remote
reactivation can reopen a Done issue. Mounted reconciliation discovers remote events; the existing PR monitor also
retries persisted intents after blockers clear. Explicit user archive keeps its
existing unconditional behavior. Remote-read and database failures fail closed.

Keep the guard and the archived write atomic; separate eligibility reads followed
by the manual archive path allow activity to arrive between check and teardown.
The remote read and local write are still separate stores, not a distributed
transaction. New activity retains local reactivation but omits remote archived=false while
completion intent is unacknowledged. Explicit unarchive acknowledges old intent
and records a cutoff; a genuinely new completion event can archive again.
See `wiki/issue-workspace-lifecycle.md` for event identity and retry details.

## Release-gated Done (vk/931f-mark-an-issue-do)

The automatic merge → Done path (`IssueRepository::sync_status_from_workflow_signal`)
is gated on release for PRs in the repository the remote binary was released
from. The Done side effects (remote workspace archive, archive events) are
unchanged; they now fire when the release task completes a held issue. See
`wiki/release-gated-done.md`.
