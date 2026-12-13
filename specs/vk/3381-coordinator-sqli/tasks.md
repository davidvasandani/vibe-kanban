---
description: "Task list for 3381-coordinator-sqli"
---

# Tasks: Coordinator database survives an abandoned transaction

**Input**: `specs/vk/3381-coordinator-sqli/` (plan.md, spec.md, research.md)

All paths are relative to the `vibe-kanban` repository.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Setup

- [x] T001 Move `tokio` from `[dev-dependencies]` to `[dependencies]` in `crates/db/Cargo.toml` (workspace version, needs `rt`).

## Phase 2: Foundational (blocks all stories)

- [x] T002 Add `sqlite_pool_options() -> SqlitePoolOptions` to `crates/db/src/lib.rs`, with an `after_release` hook (ping, then `Ok(false)` + `error!` when `is_in_transaction()`) and a `before_acquire` hook (`Ok(false)` + `error!` when `is_in_transaction()`). Depends on: none.

## Phase 3: User Story 1 – one abandoned transaction does not stop the coordinator (P1) 🎯 MVP

- [x] T003 [US1] Build every `DBService` pool from `sqlite_pool_options()`: `DBService::new`, `new_migration_pool` (keep `max_connections(64)`), and both branches of `create_pool` in `crates/db/src/lib.rs`. Depends on: T002.
- [x] T004 [US1] Test `leaked_transaction_is_not_returned_to_the_pool` in `crates/db/src/lib.rs`: with `max_connections(1)`, leak an IMMEDIATE transaction that wrote a row, then return the connection. A new `begin_with("BEGIN IMMEDIATE")` succeeds, the row is absent, and a write commits. Depends on: T002.
- [x] T005 [US1] Test `leaked_write_lock_is_released_for_other_connections` in `crates/db/src/lib.rs`: after the leak is returned, a separate pool with a short busy timeout can write. Depends on: T002.
- [x] T006 [US1] Confirm T004 fails with the hooks removed, and record the result in tasks.md. Depends on: T004.
  - Result (2026-12-13): with `sqlite_pool_options()` stubbed to `SqlitePoolOptions::new()`, `leaked_transaction_is_not_returned_to_the_pool` and `leaked_write_lock_is_released_for_other_connections` (`database is locked`, code 5) both FAIL. `dropped_transaction_keeps_connection_pooled` passes either way. With the hooks restored, all 89 `db` tests pass.

## Phase 4: User Story 2 – abandoned requests cannot leak a write transaction (P2)

- [x] T007 [US2] Add `pub async fn begin_immediate(pool: &SqlitePool) -> Result<Transaction<'static, Sqlite>, Error>` to `crates/db/src/lib.rs`. It spawns `begin_with("BEGIN IMMEDIATE")` and maps a `JoinError` to `Error::WorkerCrashed`. Depends on: T001.
- [x] T008 [P] [US2] Replace both call sites in `crates/db/src/models/workspace.rs`. Depends on: T007.
- [x] T009 [P] [US2] Replace the call site in `crates/db/src/models/pr_discovery.rs`. Depends on: T007.
- [x] T010 [P] [US2] Replace both call sites in `crates/db/src/models/wakeup.rs`. Depends on: T007.
- [x] T011 [P] [US2] Replace both call sites in `crates/db/src/models/pull_request.rs`. Depends on: T007.
- [x] T012 [P] [US2] Replace the call site in `crates/server/src/routes/workspaces/create.rs` with `db::begin_immediate`. Depends on: T007.
- [x] T013 [US2] Test `begin_immediate_survives_caller_cancellation` in `crates/db/src/lib.rs`: drop the caller after SQLite has run BEGIN (probing the write lock from outside), alternating before and after it takes the worker's acknowledgement. Every returned connection is at depth 0 with no write lock held. Depends on: T007.
  - Review follow-up: the connection is acquired in the caller and only the handshake is spawned. Plain `begin_with` fails this test in 6 of 6 runs; the helper passes in 8 of 8.

## Phase 5: User Story 3 – normal transactions keep their connections (P3)

- [x] T014 [US3] Test `dropped_transaction_keeps_connection_pooled` in `crates/db/src/lib.rs`: drop an uncommitted transaction. The same connection (identified by a connection-local TEMP table) is reused and the write is gone. Depends on: T003.

## Phase 6: Polish

- [x] T015 Run `cargo test -p db`, `cargo check --workspace`, `cargo clippy -p db -p server --all-targets`, and `pnpm run format`. Depends on: T003–T014.
- [x] T016 [P] Write the knowledge page `wiki/sqlite-transaction-hygiene.md` and add an INDEX line in `wiki/INDEX.md`. Depends on: T015.

## Dependencies

T001 → T007 → {T008–T012 [P], T013}; T002 → {T003, T004, T005}; T004 → T006; T003 → T014; all → T015 → T016.
