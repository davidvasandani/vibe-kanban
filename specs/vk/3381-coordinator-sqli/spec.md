# Feature Specification: Coordinator database survives an abandoned transaction

**Feature dir**: `specs/vk/3381-coordinator-sqli/`

**Created**: 2026-12-13

**Status**: Draft

**Input**: User description: "Coordinator SQLite pool must never hand out a connection with a leaked open transaction (task 3381-coordinator-sqli). A cancelled begin_with("BEGIN IMMEDIATE") left a pooled connection at transaction depth 1 holding the write lock; all writes stopped (InvalidSavePointStatement, database is locked) until restart. Need: pool closes poisoned connections on release/acquire, cancellation-safe IMMEDIATE begin, regression tests."

Code lives in the `vibe-kanban` repository (`crates/db`, `crates/server`).
Technical background: `vibe-kanban/specs/vk/3381-coordinator-sqli/technical-spec.md`.

## Clarifications

### Session 2026-12-13

- Q: When a leaked transaction is detected, should the pool roll it back and reuse the connection, or close it? → A: Close it. Closing rolls back and releases locks. It does not depend on a ROLLBACK succeeding on a connection whose state is already unexpected, and a replacement connection is cheap.
- Q: Which "open transaction" signal is authoritative? → A: The driver's transaction-depth counter. This is the counter behind the incident's `InvalidSavePointStatement`. Raw SQLite autocommit state would need unsafe FFI and is unnecessary, because FR-007 forbids raw transaction SQL.
- Q: Should plain (non-immediate) `begin()` call sites also be made cancellation-safe? → A: No. sqlx acknowledges BEGIN over a rendezvous channel, so a plain begin has no unguarded post-BEGIN await. FR-001/FR-003 remain the backstop. FR-005/FR-006 target the immediate-transaction sites, which have the wider window and hold the write lock.
- Q: Which pools are covered? → A: Every coordinator pool built by `DBService`, including the migration pool. Ad-hoc pools in unit tests are excluded.
- Q: Is the "no write committed for N minutes" alert in scope? → A: No. It is a follow-up. FR-004's error log is the detection signal for now.

No open questions remain.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - One abandoned transaction does not stop the coordinator (Priority: P1)

An operator runs the coordinator. Under load, a request is abandoned (the client
disconnects or times out) while the coordinator is opening a database
transaction. Today that leaves a database connection stuck inside an unfinished
transaction that holds the single write lock. Every later write in the service
fails or times out until someone restarts it. After this change, the stuck
connection is discarded the moment it is handed back. Its unfinished work is
undone, the write lock is released, and the rest of the coordinator keeps working.

**Why this priority**: This is the incident. A 23-minute total write outage
(heartbeats, execution events, archive, wake-ups) needed a manual restart.

**Independent Test**: Deliberately leave a connection inside an open write
transaction and hand it back to the pool. Then verify that new transactions and
writes from the pool succeed and the abandoned work was not persisted.

**Acceptance Scenarios**:

1. **Given** a pooled connection was returned while inside an open write
   transaction, **When** any caller next starts a write transaction from the
   pool, **Then** it succeeds. It never fails with "attempted to call begin_with
   at non-zero transaction depth" / `InvalidSavePointStatement`.
2. **Given** the same leaked connection, **When** another connection writes,
   **Then** the write commits within normal latency and does not fail with
   `database is locked`.
3. **Given** the leaked transaction had made changes, **When** the connection is
   discarded, **Then** those changes are rolled back and are not visible.
4. **Given** a connection was discarded for this reason, **Then** an error-level
   log line identifies it, so operators can see the leak happened.

---

### User Story 2 - Abandoned requests cannot leak a write transaction in the first place (Priority: P2)

The places that open an exclusive (immediate) write transaction (automatic
archive, PR discovery, wake-up scheduling, PR record updates, workspace
creation) finish opening it even if the request that asked for it is
abandoned. If nobody is left to use it, the transaction is rolled back
normally.

**Why this priority**: It removes the most likely trigger, so the safety net in
story 1 should rarely need to fire.

**Independent Test**: Start an immediate transaction and abandon the request
mid-start, many times over. Then verify that no pooled connection is left inside
a transaction and that writes succeed.

**Acceptance Scenarios**:

1. **Given** a caller starts an immediate transaction, **When** the caller is
   abandoned at any point before it receives the transaction, **Then** no
   connection remains inside a transaction afterwards.
2. **Given** a caller is not abandoned, **Then** it receives a working immediate
   transaction with unchanged semantics: it commits on commit and rolls back on drop.

---

### User Story 3 - Normal transactions keep their connections (Priority: P3)

Ordinary code that drops a transaction without committing (an early error
return) still has it rolled back as before. The connection is reused, not
needlessly closed and reopened.

**Why this priority**: Prevents the safety net from causing connection churn on
common error paths.

**Independent Test**: Drop an uncommitted transaction, then confirm the same
connection serves the next borrower and the dropped changes are gone.

**Acceptance Scenarios**:

1. **Given** a transaction is dropped without commit, **When** the next caller
   borrows a connection, **Then** it gets the same connection with no open
   transaction, and the dropped changes are not visible.

### Edge Cases

- The rollback queued by a dropped transaction has not run yet when the
  connection is returned. The check must wait for it so a healthy connection is
  not misjudged as leaked.
- The connection's worker has died and cannot answer the check. The connection
  is closed and never reused.
- A leak is detected on acquire rather than release (a path that skipped the
  release check). That connection is also discarded, and the caller gets
  another one.
- A connection is leaked but never returned to the pool (held forever by its
  owner). That is out of scope. Every production transaction is scoped to a
  function call.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Every coordinator database pool MUST refuse to reuse a connection
  that still has an open transaction when it is returned. It closes the connection,
  which rolls back the transaction and releases its locks.
- **FR-002**: Before applying FR-001, the pool MUST let any already-requested
  rollback finish, so a normally dropped transaction does not count as a leak.
- **FR-003**: Every coordinator database pool MUST also refuse to hand out an
  idle connection that reports an open transaction at acquire time.
- **FR-004**: Each discarded connection MUST be logged at error level with its
  transaction depth.
- **FR-005**: Opening an immediate (exclusive-write) transaction MUST complete
  or roll back independently of the requesting task being cancelled.
- **FR-006**: All existing production call sites that open immediate
  transactions MUST use the cancellation-safe form.
- **FR-007**: Production code MUST NOT issue raw transaction-control SQL
  (BEGIN/SAVEPOINT/COMMIT/ROLLBACK). (This was audited: none exists today.)
- **FR-008**: Automated regression tests MUST reproduce a leaked open write
  transaction on a pooled connection and MUST fail without the FR-001 guard.

### Key Entities

- **Pooled connection**: a reusable database connection. Its transaction
  depth is the driver's count of open transactions/savepoints. It is safe to
  reuse only at depth 0.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A single leaked transaction costs at most the one request that
  leaked it. Zero subsequent writes fail because of it, compared with 1,587
  `InvalidSavePoint` and 207 `database is locked` errors in the incident.
- **SC-002**: No manual restart is needed to recover from a leaked transaction.
- **SC-003**: Regression tests for stories 1–3 pass, and the story 1 test fails
  on the pre-change code.
- **SC-004**: Healthy rollback paths do not increase connection churn: the
  story 3 connection is reused.

## Assumptions

- The leak mechanism is cancellation inside the database driver's
  begin handshake. This is inferred from driver source and incident evidence,
  not reproduced on think2 (there were no stack traces). The pool guard (FR-001–FR-004)
  is mechanism-agnostic and fixes any leak path that returns the connection.
- An optional "no write committed for N minutes" health alert is out of scope
  and recorded as a follow-up.
- Upgrading the database driver to a new major line is out of scope.
