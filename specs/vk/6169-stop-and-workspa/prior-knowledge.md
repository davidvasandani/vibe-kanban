# Prior knowledge for 6169-stop-and-workspa

- [Agent process lifecycle](../../../wiki/agent-process-lifecycle.md), abandoned starts (e524), describes the original guard. Stops revoke stale preparation under the same lock as launch. A local process can run before PGID persistence, so a dropped local spawn needs its own protection. Worker dispatch instead requires a committed job.
- The session admission section documents one queued follow-up and rejects overwrites. The finalization consumer normally claims it when a running turn exits. An undispatched execution has no monitor. Preserve independent input and surface the missed prompt.
- [Coordinator restart handoff](../../../wiki/coordinator-restart-handoff.md) keeps worker ownership and reconciliation authoritative. Preserve the existing paths for worker jobs and the requested status for shutdown.
