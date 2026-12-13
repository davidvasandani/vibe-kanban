# SQLite transaction hygiene: leaked transactions and the pool guard

The coordinator database (`db.v2.sqlite`, WAL) has a single writer. One pooled
connection left inside a transaction holds the write lock and stops **every**
write in the service until restart. That happened on 2026-12-13 (23 minutes,
think2).

## Signature

- `InvalidSavePointStatement` and `attempted to call begin_with at non-zero
  transaction depth` are the **same** sqlx error. It means a pooled connection
  was handed out with sqlx's transaction-depth counter above 0.
- Writes fail with `database is locked` (code 5), and slow statements cap at the
  30 s `busy_timeout`.
- The `db.v2.sqlite-wal` mtime is frozen, because nothing commits.
- Since this fix, look for the error-level log `closing pooled SQLite
  connection left inside a transaction` (fields `stage`, `transaction_depth`).
  It means a leak happened and the guard contained it.

## Mechanism (sqlx 0.8.6)

`SqliteTransactionManager::begin` with a custom statement such as
`BEGIN IMMEDIATE` runs `BEGIN` on the worker thread (depth += 1). After the
caller receives the acknowledgement, it awaits `lock_handle()` to confirm
`in_transaction`. `Transaction::begin` builds the rollback-on-drop guard only
after that. A caller future dropped during that await (a client disconnect drops
the axum handler, as do `timeout` and `select!`) leaves depth 1 and an open
write transaction with no guard. The pool's own release check is just a ping,
which succeeds, so the poisoned connection goes back into the pool.

The acknowledgement itself is not a window. The worker replies over a rendezvous
channel and rolls back on its own if the caller is gone, so plain `begin()`
does not leak this way.

## The rules

1. **Every `DBService` pool is built from `sqlite_pool_options()`**
   (`crates/db/src/lib.rs`). `after_release` pings first, which drains the
   rollback that a dropped `Transaction` only *queued*. It then closes the
   connection if `is_in_transaction()`. `before_acquire` repeats the check.
   Closing a SQLite handle rolls back and releases locks. Don't check before the
   ping, or every ordinary dropped transaction looks like a leak and connections
   churn.
2. **Open `BEGIN IMMEDIATE` with `db::begin_immediate(&pool)`**, not
   `pool.begin_with(..)`. It acquires in the caller (still cancellable, so an
   abandoned caller leaves the pool queue) and runs only the handshake on a
   spawned task. If the caller is gone, the finished `Transaction` drops with the
   task and rolls back.
3. **No raw `BEGIN`/`SAVEPOINT`/`COMMIT`/`ROLLBACK` SQL in production.** sqlx's
   depth counter is the guard's only signal, and raw SQL bypasses it
   (constitution LXII).

## Testing a cancellation window deterministically

`begin_immediate_survives_caller_cancellation` shows the pattern. Poll the
caller manually with `futures::poll!`. Probe from an outside connection, using
`BEGIN IMMEDIATE` with `busy_timeout(0)`: code 5 means the lock is held, so
BEGIN has run. Poll once more to take the acknowledgement, then drop the caller.
Plain `begin_with` leaks in 6 of 6 runs.

Space the probes out (2 ms). Back-to-back probes take the write lock themselves
and starve the begin in SQLite's busy-handler backoff.

## Contributed by

- `vk/3381-coordinator-sqli`
