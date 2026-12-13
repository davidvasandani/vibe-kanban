# Implementation plan: 3381-coordinator-sqli

1. **Pool options factory** (`crates/db/src/lib.rs`)
   - Add `fn sqlite_pool_options() -> SqlitePoolOptions`. It installs
     `after_release` (ping, then close if `is_in_transaction()`) and
     `before_acquire` (close if `is_in_transaction()`). Each logs
     `tracing::error!` with `transaction_depth`.
   - Use the factory in `DBService::new` (replacing `SqlitePool::connect_with`),
     `new_migration_pool` (keeping `max_connections(64)`) and `create_pool`
     (both branches).
2. **Cancellation-safe begin** (`crates/db/src/lib.rs`)
   - Add `pub async fn begin_immediate(pool: &SqlitePool) -> Result<Transaction<'static, Sqlite>, Error>`,
     which spawns `pool.begin_with("BEGIN IMMEDIATE")` on tokio and maps a
     `JoinError` to `Error::WorkerCrashed`.
   - Move `tokio` from dev-dependencies to dependencies in `crates/db/Cargo.toml`
     (workspace version, `rt` feature).
3. **Call sites**: replace `pool.begin_with("BEGIN IMMEDIATE")` with
   `crate::begin_immediate(pool)` / `db::begin_immediate(...)` in:
   - `crates/db/src/models/workspace.rs` (2)
   - `crates/db/src/models/pr_discovery.rs` (1)
   - `crates/db/src/models/wakeup.rs` (2)
   - `crates/db/src/models/pull_request.rs` (2)
   - `crates/server/src/routes/workspaces/create.rs` (1)
4. **Tests** (`crates/db/src/lib.rs` `#[cfg(test)]`), against a temp-file database
   with the production options:
   - `leaked_transaction_is_not_returned_to_the_pool`: `max_connections(1)`. Leak a
     `BEGIN IMMEDIATE` on a pooled connection by forgetting the `Transaction`, after
     writing a row in it. Return the connection. Assert that
     `begin_immediate(&pool)` succeeds, that a write commits, and that the leaked
     row is absent (rolled back). Must fail with `InvalidSavePointStatement`
     without the hooks.
   - `leaked_write_lock_is_released_for_other_connections`: `max_connections(2)`.
     After the leak is returned, a write on a separate pool with a short busy
     timeout succeeds.
   - `dropped_transaction_keeps_connection_pooled`: an uncommitted, dropped
     `Transaction` is rolled back and the same connection is reused (checked by
     `connection_id` via `SELECT` of a connection-local temp table).
   - `begin_immediate_survives_caller_cancellation`: repeatedly start
     `begin_immediate` and drop the future after the first poll. Then acquire every
     pool connection and assert depth 0 and that a write works.
5. **Verify**: `cargo test -p db`, `cargo check --workspace`, `pnpm run format`,
   `cargo clippy` for the touched crates.
6. **Wiki**: new page `wiki/sqlite-transaction-hygiene.md` plus an INDEX line.
7. **PR**: open it against `main` and merge it.
