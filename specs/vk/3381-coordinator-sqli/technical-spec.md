# Technical spec: SQLite pool must never hand out a connection with an open transaction

Task: `3381-coordinator-sqli` (branch `vk/3381-coordinator-sqli`)

## Incident recap

On 2026-12-13 05:28:12 UTC the coordinator (`vibe-kanban-dev` on think2) stopped
committing writes for 23 minutes. Errors seen:

- `Container(Sqlx(InvalidSavePointStatement))` on `POST /api/workspaces/{id}/archive/automatic`
- `pr_monitor: PR discovery failed: attempted to call begin_with at non-zero transaction depth`
- `database is locked` (code 5) on many writes, slow statements capped at the
  30 s busy timeout. The WAL mtime stayed frozen.

`InvalidSavePointStatement` and "attempted to call begin_with at non-zero
transaction depth" are the **same** sqlx error (`sqlx_core::Error::InvalidSavePointStatement`
displays as that message). It is raised by the sqlx-sqlite worker when
`begin_with(<custom statement>)` runs on a connection whose sqlx transaction
depth counter is already > 0. Both log lines prove one thing: a pooled
connection was handed out while its depth counter was still > 0.

## Root cause (mechanism, sqlx 0.8.6)

`sqlx-sqlite-0.8.6/src/transaction.rs`, `SqliteTransactionManager::begin`:

```rust
conn.worker.begin(statement).await?;          // worker ran BEGIN IMMEDIATE, depth += 1
if is_custom_statement {
    let mut handle = conn.lock_handle().await?;  // <-- second await point
    if !handle.in_transaction() { return Err(Error::BeginFailed); }
}
```

`sqlx_core::Transaction::begin` only builds the `Transaction` guard (the thing
whose `Drop` rolls back) **after** this future resolves. If the caller's future
is dropped between the worker's `BEGIN` and that point, nothing rolls back:

- **Custom-statement window** (`begin_with("BEGIN IMMEDIATE")`): the
  `lock_handle().await` is a real await. It sends `UnlockDb` to the worker
  thread and waits on an async mutex. A future cancelled here leaks a
  `BEGIN IMMEDIATE`, which holds SQLite's RESERVED (write) lock.
- There is no second window at the acknowledgement. The worker replies to
  `Begin` over a *rendezvous* channel: it blocks until the caller actually
  receives the reply, and rolls back itself if the caller is gone first. A
  plain `begin()` (no custom statement) therefore does not leak this way.

**Reproduced (2026-12-13)**: `begin_immediate_survives_caller_cancellation`
drops the caller right after it takes the acknowledgement. Against plain
`pool.begin_with("BEGIN IMMEDIATE")`, it leaks a depth-1, write-locked
connection in 6 of 6 runs. Against `db::begin_immediate` it passes in 8 of 8.

The pool then gets the connection back (the `PoolConnection` is dropped).
`return_to_pool` only pings it, which succeeds, so the connection rejoins the
idle set with `transaction_depth == 1` and an open write transaction. From then on:

- any `begin_with("BEGIN IMMEDIATE")` on it fails with `InvalidSavePointStatement`
  (pr_monitor discovery, automatic archive, wakeups, PR upserts, workspace create);
- any plain `begin()` on it becomes `SAVEPOINT _sqlx_savepoint_1`. Its "commit" is
  a `RELEASE` inside the outer transaction, so the write is **never** durable;
- autocommit statements on it also run inside the never-committed transaction;
- every other connection's write waits the 30 s busy timeout and fails with
  `database is locked` (code 5).

This matches every observed symptom: the frozen WAL, the 30 s caps, both error
strings, and the instant recovery on restart.

How cancellation happens in this service: there is no server-side request
timeout layer, but hyper drops the axum handler future when the client
disconnects. Workers call `archive/automatic` with an HTTP client timeout, so
when the pool is contended (the 05:28:08 burst of 2–3 s acquires) and a client
gives up mid-`begin_with`, the handler future is dropped inside the window.
`tokio::time::timeout`/`select!` around DB calls do the same thing.

No production code issues raw `BEGIN`/`SAVEPOINT`/`COMMIT` SQL (audit: the only
raw `query("BEGIN")` is in a `crates/db/src/lib.rs` unit test). Every
transaction goes through `pool.begin()` or `pool.begin_with("BEGIN IMMEDIATE")`,
and each site commits or returns via `?`, which drops the guard and rolls back.
So the leak is not an application-level missing commit. It is cancellation during
sqlx's begin handshake.

## Design

### 1. Pool hygiene hooks (defense in depth, the primary fix)

Every coordinator SQLite pool (`DBService::new`, `create_pool`,
`new_migration_pool`) is built from one `SqlitePoolOptions` factory that installs:

- **`after_release`**: `conn.ping().await?` first. That drains any queued
  `Rollback { tx: None }` from a dropped `Transaction`, because the worker
  processes commands in order. Then, if `conn.is_in_transaction()` (sqlx depth
  > 0), log `tracing::error!` with the depth and return `Ok(false)`. sqlx then
  closes the connection. Closing the SQLite handle rolls back the open
  transaction and releases the write lock.
- **`before_acquire`**: if `conn.is_in_transaction()`, log and return
  `Ok(false)` (closed, and another connection is used). This is an atomic load
  with no I/O. It backs up `after_release` for paths that skip it.

Result: one leaked transaction costs one connection, and at most the one
request that leaked it. It no longer costs the whole coordinator.

### 2. Cancellation-safe `BEGIN IMMEDIATE` (removes the main window)

Add `db::begin_immediate(pool: &SqlitePool) -> Result<Transaction<'static, Sqlite>, sqlx::Error>`.
It acquires the connection in the caller, which stays cancellable, so an
abandoned caller leaves the pool queue. It then runs
`Transaction::begin(conn, "BEGIN IMMEDIATE")` (what `Pool::begin_with` calls
internally) on a spawned tokio task and awaits the `JoinHandle`. If the caller is cancelled, the task still runs to completion.
Its output (`Transaction`) is dropped with the detached task, so `Drop` queues
the rollback, and the hook above confirms depth 0 before reuse. A `JoinError`
maps to `sqlx::Error::WorkerCrashed`.

Replace all 8 production `begin_with("BEGIN IMMEDIATE")` call sites with it:
`workspace.rs` (×2), `pr_discovery.rs`, `wakeup.rs` (×2), `pull_request.rs` (×2),
`server/src/routes/workspaces/create.rs`.

Plain `pool.begin()` sites keep their current form. They have no post-`BEGIN`
await, and the pool hooks remain as the backstop.

### Non-goals

- The optional "no write committed for N minutes" health check. It is a separate
  observability feature and is recorded as a follow-up. The `tracing::error!` from
  the hooks gives a clear, greppable signature in the meantime.
- Upgrading sqlx (0.8.6 is the current 0.8 line, and 0.9 is a breaking upgrade).
- Checking SQLite's raw autocommit flag through unsafe FFI. No production code
  issues raw transaction SQL, so the sqlx depth counter is the right signal.

## Acceptance criteria

1. A pooled connection that is returned with sqlx transaction depth > 0 is
   closed, not reused. A later `begin_with("BEGIN IMMEDIATE")` from the same
   pool succeeds.
2. After such a leak, other connections can write: the leaked write lock is released.
3. A normally dropped (uncommitted) `Transaction` does **not** close the
   connection, because the queued rollback is flushed before the check.
4. `db::begin_immediate` returns a working IMMEDIATE transaction, and dropping the
   caller future mid-begin never leaves a pooled connection at depth > 0.
5. `cargo test -p db`, `pnpm run backend:check`, clippy and fmt all pass.
