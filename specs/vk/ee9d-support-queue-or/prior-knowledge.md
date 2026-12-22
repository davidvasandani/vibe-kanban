# Prior knowledge

Searched wiki/INDEX.md and topic pages for composer, stop, queue and session admission.

- [Session composer prompts](../../../wiki/session-composer-prompts.md) locates shared rendering in SessionChatBox and prompt assembly in web-core. Rendered tests belong in remote-web. Keep shortcuts and narrow layouts working.
- [Agent process lifecycle](../../../wiki/agent-process-lifecycle.md) explains why a terminal row alone cannot release a session. Admission coordinates monitors and follow-ups. The normal follow-up may queue when busy, while follow_up_now requires an execution receipt.
- [Issue comment delivery](../../../wiki/issue-comment-delivery.md) describes the gap between taking queued work and inserting a new execution. Check authoritative state under admission. An empty queue alone proves nothing.
- [Refused execution recovery](../../../wiki/refused-execution-recovery.md) explains stale retry dismissal and why prompt cleanup depends on a successful send.

The local and worker finalizers discard ordinary queued messages after a kill. Queue then Stop would lose the user's correction.
