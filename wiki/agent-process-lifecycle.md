# Agent Process Lifecycle: Turn End, the Exit Monitor's Two Kill Points, and Keep-Warm

How a coding-agent turn ends at the process level, and the non-obvious traps
for anyone changing that lifecycle (e.g. keeping app-servers warm across
turns, VAS-107 fix #2).

## The identity chain

One turn = one `ExecutionProcess` row = (today) one OS process lifetime. Every
per-execution facility in `LocalContainerService`
(`crates/local-deployment/src/container.rs`) is a `HashMap<Uuid, …>` keyed by
the execution id: `child_store`, `msg_stores`, `db_stream_handles`,
`exit_monitor_handles`, `raw_log_tailers`, `cancellation_tokens`,
`adopted_pgids`. Making a process outlive its turn means re-attaching it to
the *next* turn's execution id — the streaming/log-normalization pipeline is
per-turn and must be rebuilt, not shared.

## Persistent app-server vs one-shot is implicit

There is no trait method or enum flag. The split is encoded solely as
`SpawnedChild.exit_signal: Some(..)` (Codex, OpenCode, and the ACP-backed
Gemini, Qwen, Copilot, and Grok executors — signals turn end over the wire) vs
`None` (Claude, Amp, Cursor, and Droid — exit naturally).
`ExecutionProcessRunReason::is_persistent()` is a *different* axis (true only
for `DevServer`/`BackgroundHelper`): it gates raw-log-to-file streaming and
boot re-adoption by pgid. `CodingAgent` is deliberately **non**-persistent
(asserted in tests) — don't flip that to keep an agent alive; it changes
streaming behavior. Use the narrow `SpawnedChild.keep_warm` capability
instead.

## Process liveness is not always turn liveness

The same `SpawnedChild.exit_signal` split governs final-output reconciliation.
For a natural-exit executor (`exit_signal: None`), a still-live owned child is
positive evidence that the turn remains active, so quiet final assistant output
must not trigger cleanup. For a signal-driven executor (`exit_signal: Some`),
the app-server child may legitimately outlive the protocol turn; child liveness
therefore proves only process liveness, not turn liveness.

If final assistant output becomes quiet and the signal-driven terminal event is
lost, the bounded reconciliation timer must be allowed to expire even while the
child lives. The exit monitor then reaps the exact owned group and records
`indeterminate`—never `completed`—so the authoritative process stream clears
the UI's stale Stop state. Applying the natural-exit liveness rule to both
lifecycle shapes re-arms the timer forever for Codex-style app servers.

Cluster execution has the same split at a second boundary. The coordinator's
worker-job lease proves that the worker process still owns the dispatch, but for
a signal-driven executor it does not prove that the protocol turn is active.
After quiet final output, a current lease may defer reconciliation only for a
natural-exit executor. Otherwise a lost terminal event plus regular lease
renewals re-arms the coordinator timer forever even after the worker-side child
rule is correct.

The worker must also retain `SpawnedChild.exit_signal`. Its generic execution
loop originally destructured `SpawnedChild` down to only `child` and
`mcp_refresh`, silently dropping the terminal channel, then polled only
`child.try_wait()`. That makes every signal-driven executor permanently running
on a cluster worker because its app-server is expected to stay alive. Worker
execution must select/poll both authorities: an executor signal classifies the
turn and reaps the process, while natural-exit commands and executors continue
to classify from OS exit status.

## The exit monitor kills twice

`spawn_exit_monitor` has **two** kill points; guarding only the obvious one
still reaps the process:

1. **Exit-signal branch**: on the executor's turn-completion oneshot it calls
   `kill_process_group` (SIGINT→SIGTERM→SIGKILL to the whole group via
   `killpg`, `crates/utils/src/process.rs`).
2. **Monitor tail**, after finalization (DB completion, commit, next-action,
   log flush): it `start_kill()`s the child "to SIGKILL orphaned children
   (e.g. MCP servers)" and then removes it from `child_store` — and removal
   drops the handle, whose `kill_on_drop(true)` kills again.

The keep-warm substrate (task 1a64) threads one `kept_warm` decision
(`should_keep_warm(keep_warm, is_success, was_stopped)` — clean success only)
past **both** points; failure, explicit stop, and non-warm executors keep
today's reap.

## The OS exit watcher is a poll loop, not a wait

`spawn_os_exit_watcher` polls `try_wait()` every 250ms and reports through a
oneshot. Dropping the receiver does **not** stop the task — it must check
`tx.is_closed()` each iteration or it spins forever against a deliberately
long-lived child (found by Codex review of the keep-warm change). General
rule: any watcher keyed to "process will die soon" breaks when a process is
allowed to live.

## Teardown only stops `Running` executions

Workspace/attempt teardown (`try_stop`) calls `stop_execution` only for
executions whose DB status is `Running`. A warm child's turn row is
`Completed`, so once `keep_warm` is enabled the warm registry must own
reaping at attempt/workspace end explicitly — otherwise the app-server
outlives its deleted worktree. Phase 2 (task 826e) closed this: a
`ContainerService::reap_warm_processes_for_session` hook (default no-op,
overridden by `LocalContainerService`) is called from `try_stop` for **every**
session regardless of status, plus `stop_execution` reaps by session key, and
`kill_all_running_processes` (shutdown) drains the whole registry — because a
warm `CodingAgent` is `Completed` (missed by `find_running()`) **and** is not in
the persistent-process boot re-adoption path, so nothing else would reclaim it.

## Phase 2 warm registry: the reuse mechanism and its concurrency traps

The warm registry (`warm_app_servers: HashMap<session_id, WarmAppServer>` on
`LocalContainerService`, task 826e) is the single owner of a kept-warm process.
Non-obvious gotchas found building it (several via adversarial Codex review):

- **`base_url` is discovered asynchronously**, *after* `spawn` returns (OpenCode
  prints its listening URL from the spawned task). So the reuse handle can't ride
  on `SpawnedChild` synchronously — it's surfaced over a
  `oneshot` (`SpawnedChild.warm_reuse`). At warm-turn-end the value is already
  sent, so the exit monitor reads it with `try_recv` (not `.await`) to avoid any
  suspension window.
- **Park before finalization, not after.** The exit monitor must move the child
  into the registry *before* it runs `try_start_next_action`/queued-follow-up
  dispatch, or an immediately chained follow-up misses the warm entry and
  cold-starts.
- **Insert-before-remove (no invisibility gap).** `park_warm_child` inserts into
  the registry *before* removing from `child_store`, so a concurrent teardown
  always finds the child in at least one owner — never a gap where it is in
  neither and leaks.
- **Owned child via `Arc::try_unwrap`.** The registry holds
  `Arc<RwLock<AsyncGroupChild>>`; reuse needs an owned `AsyncGroupChild`
  (`SpawnedChild.child`). Once removed from the registry the Arc is uniquely
  owned, so `try_unwrap` succeeds — but **only** because the idle sweep is
  written to *not* clone child handles. If a sweep held a transient clone,
  `try_unwrap` would fail and (naively) kill a healthy server. On the
  should-not-happen shared case, re-park instead of killing.
- **Generation-conditional reap.** The idle sweep collects stale candidates under
  the registry read lock, drops it, then reaps — so it must reap *only if the
  entry's `last_active` still matches* (`reap_warm_entry_if_unchanged`), else it
  can kill a server that was reaped-and-re-registered in the window.
- **Never hold the registry lock across a child-kill/`try_wait` await** (and vice
  versa) — reap removes under the map lock, then kills after dropping it.
- **Cold-start fallback must be clean.** A warm follow-up validates the server
  synchronously (`check_warm_server_ready`) before reuse and, on any pre-spawn
  error, kills the server's *process group* explicitly (not `kill_on_drop`, which
  only reaps the direct child and is treated as unreliable here) so the container
  can cold-start with no orphan. An alive-but-hung server thus cold-starts instead
  of failing the turn.
- **Re-tracking a warm child** installs a fresh stdout pipe, but its stderr was
  consumed by the first turn's forwarder — so `track_child_msgs_in_store` must
  tolerate an absent stream (treat as empty) rather than `expect` it.
- **Enablement is gated** behind env `VK_KEEP_WARM_AGENTS` (default off): the
  executor declares `keep_warm: true`, the container ANDs it with the gate, so
  default behavior is byte-for-byte unchanged (the live reuse path is
  unobservable in CI — Constitution IV). Idle window default 30 min, swept every
  5 min.
- **Phase 3 decisions (task 826e):** Codex warm reuse is deferred — its
  `turn/completed` is coupled to the reader-loop teardown (breaking the loop →
  `send_exit_signal` → kill), so warming it needs an out-of-band per-turn
  completion signal. ACP is deliberately left one-shot — resume already replays a
  `.jsonl` transcript into a fresh process, so warm reuse buys the least.

## Queued follow-ups must survive early finalization

Queued messages are normally claimed in the exit monitor's general finalization
block. A coding-agent action may carry a cleanup `next_action`, so
`should_finalize` is false until that cleanup finishes. When the coding turn
makes no repository changes, the monitor deliberately skips cleanup and manually
finalizes instead. Any pending handoff normally performed by the bypassed block
must happen before that manual finalization.

Concretely, claim and start the queued follow-up before setting the
`already_finalized` guard. Otherwise the message remains in the in-memory
`QueuedMessageService` forever even though the task is complete. Share scratch
deletion and queued execution start logic with the normal consumer, and fall back
to finalization if the queue is empty/cancelled or execution start fails. The
general lesson is that an early-finalization shortcut must audit and preserve
all handoffs owned by the block it bypasses, not only completion notification.

## `ScheduleWakeup` is denied, not honored (VAS-283)

The Claude Code harness offers a `ScheduleWakeup` tool: the agent parks its turn
and expects a supervising loop to re-invoke it after a delay. VK has no such
loop — a turn is one process and it is reaped at turn end (both kill points
above), so any in-process wake-up timer dies with it. Left alone the tool
returns *success*, the agent ends its turn having done nothing, and the
execution is recorded `completed` / `exit_code 0` — a silent task abandonment.

`ScheduleWakeup` is purely a harness-side tool: VK never receives the request as
an actionable event, it only sees the `ToolUse` in the normalized log stream. So
the fix lives at the tool-permission boundary VK *does* control when it launches
the CLI (`crates/executors/src/executors/claude.rs`), as two independent layers:

1. **`--disallowedTools=ScheduleWakeup`** in every permission mode
   (`build_command_builder`) — the harness-native "tool unavailable" signal.
2. **A PreToolUse `deny` hook** matching `^ScheduleWakeup$` in every mode
   (`get_hooks` → `DENY_SCHEDULE_WAKEUP_CALLBACK_ID`, handled in
   `claude/client.rs::on_hook_callback`). The deny is checked **before** the
   `auto_approve` short-circuit so it also fires in bypass/auto mode — the mode
   the incident occurred in — and the catch-all approve/ask matchers explicitly
   exclude `ScheduleWakeup` so the deny is unambiguous. The reason string
   (`SCHEDULE_WAKEUP_DENY_REASON`) tells the agent to do the work inline or leave
   a follow-up, so it keeps working instead of parking.

Residual dependency (unverifiable from this repo): both layers assume the CLI
subjects the harness-injected `ScheduleWakeup` tool to `--disallowedTools` /
PreToolUse hooks like a normal registry tool. It appears in the tool registry
like any other tool, so this holds in practice, but a harness change could
bypass both — in which case the CLI-independent fallback is to detect the
`ScheduleWakeup` `ToolUse` during log normalization and surface it.

This is the cheap "make the failure honest" guardrail (VAS-283 option A). The
real capability — persist `(session_id, fire_at, prompt)` and re-invoke via the
existing `--resume` + `QueuedMessageService` paths (option B) — is deferred to
be designed alongside VAS-132 ("Issue Background Tasks as Sub-Issues"), which
covers the same gap (agent-initiated work that outlives the current turn) from
the background-subagent angle.

**Generalized to the whole background-poller class** — see [[vk-pollers]].
`ScheduleWakeup` is one member of it; the others (Claude's
`Bash(run_in_background)` + `Monitor`/`TaskOutput`/`TaskStop`, Codex's
`unified_exec` `exec_command`/`write_stdin` session) are closed the same way, and
the replacement is a VK-owned poller riding this page's background-helper/pgid
substrate. Two findings from that work generalize back here: denying tool *names*
is insufficient when the vendor's real path runs through a **parameter**
(`run_in_background`) plus an undeniable tool (`Read` on the output file); and a
vendor identifier must be read from the artifact that actually executes — the
Claude npm package is a stub whose `sdk-tools.d.ts` lists schema titles, not wire
tool names. Timed wakeups remain deferred: a vk poller runs a command, not a turn.
Tracked child completion now resumes the exact parent through durable delivery;
see [tracked-background-subtasks.md](tracked-background-subtasks.md). This does
not add arbitrary scheduled agent turns.

## Output cleanup must not block terminal evidence indefinitely

For signal-driven executors, the protocol completion signal is the turn
boundary. Descendants can retain inherited stdout or stderr file descriptors
after the app-server is stopped, preventing a reader from ever observing EOF.
Output draining therefore needs a short bound followed by task cancellation;
cleanup liveness must never become unbounded user-visible turn liveness. Normal
draining remains before terminal journal closure so already-buffered final
output is retained.

This ordering matters independently of reconciliation timers: until the worker
record becomes terminal, the coordinator has authoritative positive ownership
evidence and correctly keeps Stop visible.

## What already survives restarts (reuse, don't reinvent)

`ExecutionProcess.pgid` is persisted at spawn; boot-time adoption
(`adopted_pgids`, `kill_orphan_process_group`, `process_group_alive`) reclaims
or cleans up groups from a previous server instance — built for dev servers
(PR #55), extended to background helpers (VAS-111/PR #84). Warm agents and the
deferred Tier-3 restart-survival designs (exec-in-place upgrade vs
supervisor/runner split — trade-offs in
`homelab/specs/vk/1a64-coding-agent-pro/research.md`) all build on this pgid
substrate.

Worker-owned executions survive a coordinator restart without any of this:
shutdown hands them off (no cancel, no WIP commit) and boot re-attaches the
event tracker from the acknowledged cursor with a seeded MsgStore — see
[[coordinator-restart-handoff]]. Only coordinator-local agents still need the
Tier-3 designs. Work that merely has to run on the coordinator *host* can
use the colocated worker there instead (homelab `colocatedWorker`).

## Enablement order (why OpenCode first)

OpenCode's child is an HTTP server; its stdout matters only until the
listening URL is printed, and turns stream over HTTP — so re-attach needs only
the stored `base_url` + password. Codex (stdio JSON-RPC; turn end currently
*breaks the reader loop*) and ACP (connection dropped after the turn-end
`cancel`) need their transports kept alive across turns.

## Session admission and finalization

`with_session_admission` is shared by initial startup, direct/UI/MCP follow-ups,
comment delivery, and exit-monitor finalization. Initial startup acquires it
before publishing the session row. A task-local scope allows nested lifecycle
continuations; spawned tasks acquire their own guard. Acquire session admission
before the workspace execution gate. During exclusive workspace restart, only
persistent-helper replay bypasses session admission; coding launches cannot.

A terminal database row does not mean the worktree is free. Remote monitors can
publish terminal state before entering finalization. Admission checks all
nonpersistent execution monitors, including setup and cleanup, and finalizers
remove their monitor handle under admission before handing ownership back.
Standalone parallel setup can outlive coding; both monitor paths drain accepted
follow-ups after the remaining setup/finalization work ends.

The direct follow-up route previously had no busy check at all: UI queueing was
a separate endpoint and MCP called the direct route. The incident therefore did
not require a narrow startup race. A busy direct follow-up now returns
`{"queued":true}`; it rejects an occupied queue slot instead of overwriting
accepted work. The explicit queue-edit endpoint still replaces the queued text.
History-reset retries reject busy sessions. Durable comment delivery uses
`follow_up_now`, so queue acceptance is never mistaken for an execution receipt.

SQLite INSERT/UPDATE triggers reject a second running coding execution without
rewriting legacy duplicates. Worker admission independently tracks spawn-pending
ownership and child liveness; terminal state alone cannot release a session.
Execution-ID replay remains idempotent. Under the worker-wide jobs lock, use
nonblocking child/state lock attempts and treat uncertainty as busy: waiting
there can freeze unrelated sessions behind a stuck reap.

## Abandoned starts and the launch boundary (`vk/e524-debug-stuck-sess`)

`start_execution_admitted` inserts the execution row as `Running` and then
awaits `dispatch_execution`, all inside the caller's future. For a UI
follow-up that future is the HTTP request. Its failure handling only runs
when dispatch returns `Err`. If the future is dropped, or hangs, between the
insert and the first launch step, the row stays `Running` with no worker job,
no child and no `pgid`.

How to recognise it: `running`, `pgid` null, `updated_at == created_at`,
`GET /api/execution-processes/{id}/worker-job` returns null on a worker-placed
workspace, the raw log is unreadable, and the worker journal never mentions
the execution id. The coordinator log shows the follow-up request and nothing
after it.

Why it could not be stopped: `stop_execution` found no owner and returned
`Child process not found` without touching the row. That return is deliberate
for a row that launched (see `docs/knowledge-base/interrupted-worktree-recovery.md`).
`try_stop`, which is what the UI Stop button calls, swallowed the error at
`debug` and the route answered 200. So Stop looked like it did nothing, and
only a coordinator restart (boot orphan cleanup) cleared the session.

### Stop and workspace restart after interrupted launch (`vk/6169-stop-and-workspa`)

`ExecutionStartGuard` registers before `ExecutionProcess::create_tracking_insert`.
That insert exposes the prompt before the subsequent repository state writes
and readback. Dropping the guard during preparation schedules a conditional
failure. Stop can revoke preparation after 120 seconds. It leaves a `Stopped`
entry until the live guard exits so a delayed start cannot resume and launch.

Call `begin_execution_launch` immediately before the first operation that
could make something run. The registry lock serializes this transition with
Stop. Both launch paths reject an unowned stop while the launcher is live.
The difference after cancellation is the order of durable evidence.

| Boundary | What a dropped future means | Stop behavior |
| --- | --- | --- |
| Worker job creation | Dispatch requires `create_owned_pending` to have committed a job for a running row. | For `LaunchInterrupted`, try the conditional terminal update. A job or PGID vetoes it. |
| Local spawn or warm reuse | A child can run before the PGID is recorded. | Preserve `LocalLaunchInterrupted` for boot recovery and worktree snapshotting. |

The SQL statements exclude each other even if the caller disconnects while
SQLite is executing. `terminalize_if_unlaunched` requires a running row with
a null PGID and no worker job. The worker insert requires a running row.
`terminalize_unlaunched_stop` keeps the write, removal of the interrupted
entry and resend diagnostic together in a backend task. The original prompt
remains in history. Stop does not replay it.

Workspace restart normally waits for the current turn to exit. An interrupted
worker launch may have no exit monitor, so the wait loop attempts the same
guarded stop without cancelling a real worker. After stop confirmation and
release of the workspace gate, `resume_unclaimed_workspace_restart` checks for
a live monitor under session admission. Otherwise it can claim the matching
committed restart once. A remaining running row alone cannot consume it.

Both consumers use `RestartAdmission`. Cancellation wins until admission
takes ownership immediately before the execution insert. After admission,
use Stop. The insert reports when history owns the prompt so a failed restart
restores only unrecorded user input. A failed teardown preserves the message
through delayed killed-turn finalization. Explicit cancellation discards it.
A finalizer that skips launch after an indeterminate exit must also finish
the claim so the next restart can use the restored message. Parallel setup
completion alone cannot authorize consuming restored input.
Editing a retained queue entry replaces it even after Stop leaves the session
idle. Only an empty queue can use the immediate start path on a queue POST.
Test the boundaries in `abandoned_start_tests`, `unlaunched_terminalization_tests`
and `queued_message::admission_tests`.

A hung start still holds session admission until it returns. Dispatch
preflight has no timeout.

## Claude native peers and stable identity

VK names Claude processes `vk/<full workspace UUID>/<full session UUID>` through
`VK_AGENT_NAME`, `--name`, and `CLAUDE_CODE_SESSION_NAME`. Execution IDs, cwd
basenames, PID counters, and short UUID prefixes are not session identities.

For the pinned Claude Code 2.1.322 (re-verified from 2.1.281), VK disables native `ListAgents` / `ListPeers`
and `SendMessage` through both CLI exclusions and deny hooks, including bypass
mode. A private temporary settings file forces `crossSessionInbound=refuse`,
preserving profile settings without putting their contents on argv. It stays
alive with the protocol reader. Invalid settings fail closed. The binary can
fall back from long runtime socket paths to a shared `/tmp` directory, so a
per-workspace TMPDIR alone is not reliable isolation.

Prompt guidance treats an unexpected same-worktree peer as a lifecycle bug and
forbids guessing that another session is a restarted teammate. Native peer
messaging is disabled; explicitly authorized VK delivery remains separately
addressed and attributed. When upgrading Claude, recheck the setting and native
tool names. Unit tests and a native SDK initialization smoke test validate the
configured policy and CLI acceptance; they do not prove a deployed two-peer
message delivery test.

## Contributed by

- vk/5de6-background-jobs

- vk/1a64-coding-agent-pro
- vk/826e-coding-agent-war
- vk/9f36-vk-queued-messag
- vk/869c-vk-background-po
- vk/7655-turn-ends-aren-t
- vk/80c1-tasks-should-sur

- vk/0890-investigate-a-fo
- vk/7c99-add-new-claude-m
- vk/e524-debug-stuck-sess
- vk/6169-stop-and-workspa

### Owner-bound issue reply receipts

A guarded issue reply saves the comment and binds its author, original
creation time, target session and expected turn. The coordinator rechecks the
saved comment and session under admission before launching. Repeated creates
return the same delivery record for that identity.

Worker admission means the worker owns the execution. The worker records
whether it saw the child start and retains that evidence in its recovery
inventory. The coordinator matches the inventory entry against the execution,
workspace, assigned worker, request digest and worker job ID when available.
Local process evidence, a vendor session receipt or a completed execution can
also confirm the start. A proven pre-launch rejection settles the receipt as
failed. A missing job or lost acknowledgement leaves the same action pending
confirmation and does not trigger a second launch.

The receipt sweep can recover the execution reference from the original
comment marker after restart or a transient database failure. Receipt updates
for earlier executions do not supersede newer questions. For rollback, pause
the upstream reply bridge and resolve pending correlations against the original
executions before resuming. Retain the additive delivery migration and ledger.
