# Session composer prompt actions

An empty (including whitespace) idle existing-session composer renders Continue,
What’s left and Status. These send `Continue working on this task`,
`What’s left on <simple_id>` and `Status` respectively. New-session, review
comment, queue, stop, approval, question and edit actions keep their existing
behavior. Keyboard submission still requires content.

`packages/ui/src/components/SessionChatBox.tsx` owns presentation. The
`onSend(message?: string)` argument is an explicit prompt override; ordinary
Send wraps the callback so an event cannot accidentally become prompt text.
The shared container passes the override through its existing prompt builder,
send hook, recovery and successful-send cleanup rather than mutating the draft
and immediately submitting a stale React closure. Draft restoration gates both
visible actions and explicit prompt submission.

Issue identity comes from `useWorkspaceIssueComments(workspaceId)`, already
used and cached by the conversation list. Its `issue.simple_id` is the readable
ID; the UUID is not a substitute. What’s left is disabled until this identity
is available. The query key includes host and workspace, keeping switches scoped.

The shared ChatBoxBase footer wraps controls and caps its action group's width
so multiple actions can fit narrow composers. Rendered tests live in
`packages/remote-web/src/test/SessionChatBox.test.tsx`. This repository uses
Vitest 2: assert call count and arguments separately, rather than using the newer
`toHaveBeenCalledExactlyOnceWith` matcher.

## Queue or Interrupt during a coding turn

Queue remains the keyboard action. Interrupt & send stops the selected coding
process and starts a new turn in the same session. Stop alone still discards
ordinary queued work. Combining Queue with Stop would lose the correction.

The [interrupt route](../crates/server/src/routes/sessions/interrupt.rs)
takes the displayed process ID. It reserves the session under admission,
checks for competing work and releases admission while it awaits the stop.
The exit monitor needs admission to finish. A successful stop call alone can
leave the process indeterminate. Require a killed or naturally completed
process and its own finalized turn boundary, then check the target and queue
again under admission before immediate dispatch. A timeout can leave the old
turn stopped and the new message unsent. Keep the draft and let the user
decide whether to retry. See [agent process lifecycle](agent-process-lifecycle.md).

The session key remounts the composer. Keep pending submissions and failures
in the session-scoped store in `useSessionSend`, including Queue's draft
save. Serialize saves per scratch and block preset writes during interruption.
Local web conditionally updates and removes the loaded or saved revision.
Compare both timestamp and payload because SQLite writes can share a
millisecond. Invalidate the lingering draft stream so a remount cannot load a
submitted correction before the deletion event arrives. Remote web compares
the saved browser entry before cleanup. Capture the submitted review comments
so later edits survive the handoff.

## Contributed by

- vk/bab2-button-prompts
- vk/ee9d-support-queue-or
