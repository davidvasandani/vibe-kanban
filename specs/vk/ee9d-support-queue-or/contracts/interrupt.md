# Session interrupt

POST /api/sessions/{session_id}/interrupt?process_id={process_id} takes CreateFollowUpAttempt with a nonempty prompt, selected executor_config and null retry/reset fields. Requires the latest running coding agent in that session and an empty queue. Success has the same started process response as follow-up. Conflicts, uncertain termination and launch errors are failures. Never silently enqueue a replacement. An error may occur after the original process stopped.

Local web includes the saved `draft` scratch in the request body. After dispatch the server deletes that revision only if the session ID, type, timestamp and payload match. Remote web sends null and cleans up its own browser storage. A storage failure prevents interruption.

Before interrupting, the web client creates a missing draft or supplies the editor’s last saved or loaded scratch as `expected` on PUT /api/scratch/{scratch_type}/{id}. A revision conflict aborts the send before stopping the agent. The browser storage path checks the same condition locally.
