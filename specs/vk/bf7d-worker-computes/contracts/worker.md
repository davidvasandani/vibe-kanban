# Worker protocol

Optional serde fields on ExecutionDispatch and TerminalEvidence are omitted when absent. Older readers ignore them. An absent request skips computation. An absent result requires fallback. A pre-scan fingerprint records the file stamps in worktree order. Automatic commits update only the index and checked-out branch stamps for repositories actually committed. An empty dirty list and all-zero counts are valid. Dirty names only select from the coordinator's own repository records. Neither field affects process status or acknowledgement ordering.
