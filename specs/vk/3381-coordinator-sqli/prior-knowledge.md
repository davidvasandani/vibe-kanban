# Prior knowledge: 3381-coordinator-sqli

I searched the project knowledge base (`wiki/`, 70 pages) for SQLite, transaction,
IMMEDIATE, pool, busy and cancellation. No page covers sqlx pool hygiene or
transaction-depth leaks, so this is new ground. These pages are relevant:

## `wiki/issue-workspace-lifecycle.md`
- Automatic archive admission and scheduling **share immediate transactions**
  (`BEGIN IMMEDIATE`) over `workspace_archive_intents`. That is the first failing
  call in the incident (`try_archive_with_remote_intents`), and it explains why the
  error is `InvalidSavePointStatement`: these paths use `begin_with`, which refuses
  to nest.
- The PR monitor retries persisted intent after holds clear, so it keeps calling
  `begin_with("BEGIN IMMEDIATE")` about once a second. That matches the ~1/s
  "non-zero transaction depth" rate.

## `wiki/durable-session-wakeups.md`
- Wake-up limit checks, reactivation, the wake-up record and its delivery row
  commit in **one SQLite immediate transaction** (`wakeup.rs`, two
  `begin_with("BEGIN IMMEDIATE")` sites). These are also affected by a poisoned
  pooled connection.

## `wiki/workspace-creation-reliability.md`
- Established stance on cancellation: "A cancelled queued caller releases its
  local mutex", and "Do not add unconditional release in guard Drop: blocking Git
  work may continue after its async waiter is cancelled." Precedent: treat
  cancellation of request futures as a real path that needs tests and explicit
  design, not as an edge case.
- Regression tests "must fail against the old implementation". Apply the same bar
  here.

## `wiki/self-hosted-deployment.md`
- The coordinator is a single SQLite writer (that is why blue/green was rejected).
  One held write lock stops **all** writes, which is the blast radius in this incident.

## `wiki/coordinator-nfs-load.md`
- Diagnostics precedent for think2 (`ssh think2`, D-state thread counting). The
  incident ruled out NFS and disk: no iowait and no D-state, and the database is
  on local disk (WAL requires that; see `crates/db/src/lib.rs`).

## Takeaways for spec and plan
- The fix belongs in `crates/db` (pool construction in `DBService`), plus the
  eight `BEGIN IMMEDIATE` call sites.
- Tests must reproduce the poisoned-connection state and must fail without the fix.
