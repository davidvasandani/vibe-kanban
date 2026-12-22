# Implementation sequence

1. Separate the local spawn boundary from worker job creation in the services registry. Only worker launch requires the atomic job insert before dispatch. Keep live launches and uncertain local spawns protected.
2. Let explicit stop use the conditional terminal write on interrupted worker launches. Remove the stale entry only on success, publish a resend diagnostic and keep the prompt history.
3. Handle workspace restart without an exit monitor. After proving stop, atomically claim a still-queued restart with the existing queue mechanism, preserving edits, cancellation and the single consumer. Reuse the existing continuation launch.
4. Exercise the dropped guard, guarded write, owner races, and restart handoff with regression tests. Format and run focused checks, independent review and documentation.
