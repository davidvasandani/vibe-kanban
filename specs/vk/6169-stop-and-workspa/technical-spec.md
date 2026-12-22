# Recover a follow-up interrupted before dispatch

Task 6169-stop-and-workspa. A cancelled launch can strand a running row and block the session. Stop and workspace restart must recover that turn without restarting the server.

Use the shared unowned stop path after worker, child and adopted process handling. Distinguish dropped starts from live starts under the start registry lock. For an interrupted launch with no owner, conditionally change running to killed only while the database still shows no PGID and no worker job. Retire the abandoned registry entry on success. Keep the current stop veto for active launches and the existing owner and recovery paths for evidence of dispatch. Do not let a stale read authorize continuation.

Preserve user input. Ensure the interrupted prompt can be resent or its slot released without discarding a separate queued follow-up. Verify restart uses the same stop proof before resuming. Exercise cancellation after row creation and launch boundary, late ownership evidence, repeated stop and active starts. No schema, deployment or external service change.
