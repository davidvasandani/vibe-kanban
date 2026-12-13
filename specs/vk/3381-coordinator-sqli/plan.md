# Implementation Plan: Coordinator database survives an abandoned transaction

**Feature dir**: `specs/vk/3381-coordinator-sqli/` | **Date**: 2026-12-13 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/vk/3381-coordinator-sqli/spec.md`

All source paths below are in the `vibe-kanban` repository.

## Summary

The coordinator's sqlx SQLite pool can take back a connection whose transaction
depth is > 0, holding the single write lock. The most likely leak path is a
request future cancelled during sqlx 0.8.6's `begin_with` handshake (see
[research.md](research.md)). The fix has two parts:

1. **Pool guard**: every `DBService` pool installs an `after_release` hook
   (ping to flush queued rollbacks, then close if `is_in_transaction()`) and a
   `before_acquire` hook (close if `is_in_transaction()`), each logging at `error!`.
2. **Cancellation-safe begin**: `db::begin_immediate(&SqlitePool)` runs
   `begin_with("BEGIN IMMEDIATE")` on a spawned tokio task, and all 8 production
   call sites use it.

## Technical Context

**Language/Version**: Rust 2024 edition (workspace toolchain)

**Primary Dependencies**: sqlx 0.8.6 (`sqlite`, `runtime-tokio`) and tokio (moves from dev-dependency to dependency in `crates/db`)

**Storage**: SQLite in WAL mode, `busy_timeout` 30 s (`crates/db/src/lib.rs`)

**Testing**: `cargo test -p db` (`#[tokio::test]` against temp-file databases)

**Target Platform**: Linux coordinator (`vibe-kanban-dev` on think2)

**Project Type**: web service (axum) backed by a library crate (`db`)

**Performance Goals**: hooks add one worker ping per release (a channel round trip, no SQL) and one atomic load per acquire

**Constraints**: no unsafe FFI, no sqlx major upgrade, no change to transaction semantics

**Scale/Scope**: 1 file for the pool and helper, 5 call-site files, about 4 tests

## Constitution Check

Checked against `vibe-kanban/.specify/memory/constitution.md` (the governing
constitution for this code; homelab's file is a per-task log for homelab services).

| Principle | Status |
|---|---|
| I Clarity | Pass. One options factory and one helper, each documented with the reason it exists. |
| II Test the contract | Pass. Regression tests reproduce the poisoned state and fail without the guard. |
| III Small steps | Pass. No new subsystem. The change is pool options plus a helper. |
| VI Don't rebuild | Pass. Uses sqlx's built-in `after_release`/`before_acquire` hooks. |
| XII Async handoffs | Pass. The begin handshake becomes owned by a spawned task. Its output is dropped (rolled back) if the requester is gone. |
| XV Fail safe and loud | Pass. A poisoned connection is closed, never reused, and logged at `error!`. |
| LXII (new, this task) | Implemented by this plan. |

No violations, so no complexity tracking is needed.

## Project Structure

### Documentation (this feature)

```text
specs/vk/3381-coordinator-sqli/
├── spec.md
├── plan.md
├── research.md
└── tasks.md
```

`data-model.md` and `contracts/` are not needed. There is no schema or API
change, and the HTTP contracts are unchanged.

### Source Code (vibe-kanban repository)

```text
crates/db/
├── Cargo.toml                      # tokio -> [dependencies]
└── src/
    ├── lib.rs                      # sqlite_pool_options(), begin_immediate(), tests
    └── models/
        ├── workspace.rs            # 2 call sites (try_archive_with_remote_intents, update)
        ├── pr_discovery.rs         # 1 call site (apply_discoveries)
        ├── wakeup.rs               # 2 call sites
        └── pull_request.rs         # 2 call sites
crates/server/src/routes/workspaces/create.rs   # 1 call site
wiki/sqlite-transaction-hygiene.md               # knowledge page
wiki/INDEX.md
```

## Phases

1. **Foundation**: `sqlite_pool_options()` and `begin_immediate()` in `crates/db/src/lib.rs`, plus the Cargo dependency.
2. **Wire pools**: `DBService::new`, `new_migration_pool`, `create_pool` (both branches).
3. **Call sites** [parallel by file]: 8 replacements.
4. **Tests**: the leak is not reused, the lock is released, a healthy drop keeps its connection, and begin survives cancellation. Verify the leak test fails with the hooks disabled.
5. **Verify**: `cargo test -p db`, `cargo check --workspace`, `cargo clippy -p db -p server`, `pnpm run format`.
