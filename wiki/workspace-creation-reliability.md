# Workspace creation: repository ownership and failure evidence

## Align the local queue with durable ownership

Repository administration is leased by registered repository UUID in SQLite.
The coordinator-local checkout and a shared bare store have different canonical
common directories while representing that same UUID. A path-keyed local admin
mutex therefore permits both callers through, only for one to fail its durable
claim. Use repository UUID for both layers. The separate Git operation mutex
continues to protect the physical common directory.

The failure appears to the user as a generic creation failure. Coordinator logs
name the workspace UUID and the specific repository administration lock. These
logs, not the frontend wording alone, identify the failed phase.

## Wait only before side effects

Cancellation or coordinator restart can leave an unexpired lease. Returning
"lock busy" immediately makes a transient ownership condition a terminal
workspace failure. Poll the existing atomic acquisition predicate until its
owner releases or the lease expires, with a monotonic budget equal to the
configured lease duration and 100 ms sleeps. The coordinator currently uses a
five-minute lease. An in-flight database call may exceed the polling budget;
database errors still return immediately rather than being retried as contention.

Never force-release the prior owner, discard fencing tombstones, or retry the
workspace workflow. Each attempt uses a fresh current time for expiry while
retaining its operation ID. Once acquired, the existing generation/operation
checks protect release. A cancelled queued caller releases its local mutex.

Do not add unconditional release in guard Drop: blocking Git work may continue
after its async waiter is cancelled. Waiting at admission does not claim to make
all Git operations cancellation-safe or renew an already-held lease.

Regression coverage should include distinct paths with one repo ID, durable
contention followed by release, retained fencing against an old owner,
abandoned-lease expiry, bounded refusal of a live lease, cancellation while
queued, unrelated IDs, and immediate propagation of database errors. The
contention regressions must fail against the old implementation.

## Distinguish an ownership rejection from a database error

"Workspace provisioning completed but ready state could not be persisted" is
emitted when the final Provisioning-to-Ready compare-and-set changes zero rows.
It is not itself proof of a SQL error. A deleted workspace or competing placement
mutation can cause it. Inspect the active database and correlate the workspace
UUID before changing transition rules; missing historical rows cannot establish
which event happened. Never respond by replaying already-completed provisioning.

On the self-hosted coordinator, the active database is `db.v2.sqlite`; retained
`db.sqlite` files belong to older schemas. Confirm the active file through the
service's file descriptors rather than assuming the first matching filename is
current.

## Creation progress is boundary evidence

The workspace remains the creation operation identity. Its queued/running/ready/
failed lifecycle is authoritative; the separate `workspace_creation_progress`
row stores only the last reported ordered phase and timestamp. Read them together
with one LEFT JOIN through `/api/workspaces/{id}/creation-progress` so terminal
failure or restart overrides stale phase activity. Rows cascade with workspace
deletion, and reports can only advance while the lifecycle is running.

Report at existing workflow boundaries, without adding retries of provisioning:
repository association, context preparation, placement, container/worktree
creation, initial execution launch, and finalization. `start_workspace` may launch
sequential setup scripts before the coding agent; launch is not proof that setup
or the agent's work has completed. Reporting is best effort and must never fail
or replay the real operation.

Progress queries belong to the creation guard and include both host and workspace
in their cache key. Poll only pending operations; ordinary workspace reads still
own ready-state handoff. Render missing historical evidence as unknown, not as
proof that a phase never started. A failed read may retain last-reported evidence,
but must stop presenting it as verified current activity. Test navigation,
rehydration, missing legacy rows, failed snapshots, and restart recovery.

## Recovering from a generated branch collision

A diff or Git-status request can arrive while initial provisioning is still preparing the checkout. Let the initial creator materialize it. A queued or running workspace without a container path cannot safely take the lazy recovery path. For worker placement, inspect generated names in the shared stores after materialization. A fetch from the registered checkout can introduce a local ref into a store.

Vibe Kanban selects one name across all selected repositories and retries once if Git reports a late collision and the partial worktrees were removed. Look for the retained branch name and repository path in the coordinator journal. An external Git client can check out a ref independently of the service lease, so rollback leaves partial refs available for inspection.

For a failed attempt, identify its full workspace UUID and exact branch. Check for live workspace and session records, worktree registrations in both the registered checkout and the shared store, uncommitted files, and commits reachable only through the ref. A matching task title alone cannot distinguish a failed attempt from its live replacement. Once a ref is confirmed abandoned and its commits are preserved, conditional deletion using its observed object ID protects against a concurrent tip change.

## Contributed by

- `vk/40fb-workspace-creati`
- `vk/855b-show-the-steps-w`
- `vk/8733-debug-workspace`
