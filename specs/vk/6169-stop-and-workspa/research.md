# Evidence

ExecutionWorkerJob::create_owned_pending inserts only for a running execution, and dispatch awaits its success. ExecutionProcess::terminalize_if_unlaunched requires the inverse evidence in one SQLite write. Whichever write wins excludes the other. A local child or warm server has no equivalent durable prerequisite.

restart_mcp_session can commit a queue entry before workspace teardown. The ordinary exit monitor removes it and waits for the workspace gate. A launch dropped before dispatch lacks this consumer. A conditional claim after stop proof can safely yield to a prior removal.
