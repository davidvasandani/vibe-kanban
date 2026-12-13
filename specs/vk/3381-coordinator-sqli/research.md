# Research: 3381-coordinator-sqli

## R1. What exactly is `InvalidSavePointStatement`?
`sqlx-core-0.8.6/src/error.rs:121`: `#[error("attempted to call begin_with at non-zero transaction depth")] InvalidSavePointStatement`.
The incident's two log strings are one error. It is raised only in
`sqlx-sqlite-0.8.6/src/connection/worker.rs` (`Command::Begin`) when a custom
begin statement arrives and `shared.transaction_depth > 0`.
**Decision**: the poisoned state is "sqlx depth counter > 0 on a pooled connection".

## R2. How can depth stay > 0 after a borrower is gone?
`sqlx-sqlite-0.8.6/src/transaction.rs` `begin()`: after `worker.begin()` (BEGIN
executed, depth += 1) it awaits `conn.lock_handle()` for custom statements.
`sqlx_core::Transaction::begin` constructs the rollback-on-drop guard only after
that future resolves. If it is cancelled in between, there is no guard and
nothing rolls back. There is no second window at the acknowledgement: the
reply goes over `rendezvous_oneshot`, so the worker blocks until the caller
receives it, and rolls back if the send fails. This was confirmed
deterministically by `begin_immediate_survives_caller_cancellation` (plain
`begin_with` leaks in 6 of 6 runs).
**Rejected**: an application-level missing commit. An audit of every
`begin`/`begin_with` site found commit-or-`?` on all paths, and no raw
transaction SQL outside one `lib.rs` test.

## R3. What does the pool do on release today?
`sqlx-core-0.8.6/src/pool/connection.rs::return_to_pool` runs `after_release`
(if set), **then** `ping()`. The ping succeeds on a poisoned connection, so it is re-pooled.
**Decision**: install `after_release`. Inside it, `ping()` first, because a dropped
`Transaction` only *queues* `Rollback{tx: None}` (`start_rollback`) and the worker
processes commands in order. Then check `is_in_transaction()` and return
`Ok(false)` to close. Closing a SQLite handle rolls back the open transaction.
**Alternative rejected**: issuing ROLLBACK and reusing the connection. The
connection's state is already unexpected, and closing is simpler and certain.

## R4. Why spawn the begin, and why acquire first?
`tokio::spawn` detaches the begin from the caller's cancellation. The connection
is acquired in the caller (Codex review), so a caller abandoned while queued
for the pool leaves the queue instead of later competing for the write lock.
The handshake uses `Transaction::begin(conn, Some(..))`, which is `#[doc(hidden)] pub`
in sqlx 0.8 and is what `Pool::begin_with` calls. If the
`JoinHandle` is dropped, the task finishes and its `Transaction` output is
dropped, which queues a rollback. The pool guard then confirms depth 0.
`Pool::begin_with` returns `Transaction<'static, Sqlite>` (an owned
`PoolConnection`), so it is `Send + 'static`.
**Alternative rejected**: wrapping every call site in a `CancellationToken`/guard
struct. That adds more code and still leaves the inner sqlx window.

## R5. Detecting real SQLite autocommit state
`LockedSqliteHandle::in_transaction` is `pub(crate)`. Using
`sqlite3_get_autocommit` would need unsafe FFI and a direct `libsqlite3-sys` pin.
**Decision**: not needed, because production issues no raw transaction SQL
(constitution LXII).
