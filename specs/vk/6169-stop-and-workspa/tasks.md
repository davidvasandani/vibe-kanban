# Tasks for 6169-stop-and-workspa

## 1. Ownership and tests

- [x] T001 [P] Implement worker versus local interruption states, guarded cleanup and cancellation/owner tests in crates/services/src/services/container.rs.
- [x] T002 [P] Define a conditional workspace restart claim and test prior consumption, edits and cancellation in crates/services/src/services/queued_message.rs.

## 2. Integration after T001 and T002

- [x] T003 [P] Wire local spawn and unowned stop, including resend guidance, in crates/local-deployment/src/container.rs.
- [x] T004 [P] Reuse continuation launch after verified teardown in crates/server/src/routes/sessions/queue.rs and crates/server/src/routes/workspaces/mcp_refresh.rs.

## 3. Verification

- [x] T005 Run focused tests and formatting over the files in T001–T004, inspect the diff and document verification.

## Verification record

The frozen dependency install, repository formatter, targeted rustfmt check and diff whitespace check passed. A temporary SQLite harness used the two production SQL statements in both serial orders and 100 concurrent races. Exactly one operation won every time. Repeated stops and a PGID veto also passed. The Rust test and build results are tracked with the pull request.

## Independent review fixes

- [x] T006 Preserve accepted user input on failed restart admission in crates/server/src/routes/sessions/mod.rs, crates/server/src/routes/sessions/queue.rs and crates/services/src/services/queued_message.rs. Check for the specific execution before restoring a user message into an empty slot.
- [x] T007 Remove cancelled, unclaimed restart ownership by queue identity and test both cancellation orders in crates/services/src/services/queued_message.rs and crates/server/src/routes/sessions/queue.rs.
- [x] T008 Keep the SQLite stop and marker cleanup together across a disconnected caller in crates/services/src/services/container.rs. Exercise this by blocking the sole connection until Stop is dropped.
- [x] T009 Transfer a claimed restart to a backend task before the next await in crates/server/src/routes/sessions/queue.rs, including immediate restarts.
- [x] T010 Record successful insertion directly in crates/db/src/models/execution_process.rs and propagate it through the services and session start paths. This supersedes T006's extra database lookup, which can fail during a database outage.
- [x] T011 Distinguish teardown failure from user cancellation in crates/services/src/services/queued_message.rs, restoring claimed user input on failure. Update both queue consumers and test cancellation precedence.
- [x] T012 Keep the workspace restart guard armed through admission in crates/server/src/routes/workspaces/mcp_refresh.rs and crates/server/src/routes/sessions/queue.rs. On teardown or admission failure, release the queue and fail the matching refresh generation, including when no exit monitor exists.
- [x] T013 Keep the claimed workspace restart cancellable during warm-process cleanup and admission. Check cancellation at the execution insert boundary and suppress restoration on explicit cancellation. Cover this ordering in crates/services/src/services/queued_message.rs.
- [x] T014 In crates/server/src/routes/sessions/queue.rs, yield only to a live monitor. Fail the restart if another running row still blocks admission without a monitor.
- [x] T015 Revert unclaimed restarts without leaving a stale cancellation on the same message timestamp. Test a session retry in crates/services/src/services/queued_message.rs.
- [x] T016 Pass the same cancellation and restoration state through the exit monitor consumer in crates/local-deployment/src/container.rs and crates/services/src/services/container.rs.
- [x] T017 Serialize queue cancellation and admission on one workspace restart entry. Reject cancellation after admission, keep failed claims addressable through restoration, and preserve reverted messages through late killed-turn finalization. Test both orders in crates/services/src/services/queued_message.rs and use the same rules in the server, services and local-deployment consumers.
- [x] T018 Settle restart claims when local or remote finalization skips launch. Test both teardown orders and retry after an indeterminate worker exit in crates/services/src/services/queued_message.rs.
- [x] T019 Keep parallel setup completion from consuming restored input when the remote agent exit was indeterminate. Extend the retry test to cover a late setup exit.
- [x] T020 Route edits of a retained prompt through queue replacement even after the session becomes idle. Cover replacement with admission_preserves_an_already_accepted_follow_up.
