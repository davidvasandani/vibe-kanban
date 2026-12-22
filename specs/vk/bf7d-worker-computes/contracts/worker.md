# Worker protocol

Optional serde fields on ExecutionDispatch and TerminalEvidence are omitted when absent. Older readers ignore them. An absent request skips computation. An absent result requires fallback. An empty dirty list and all-zero counts are valid. Dirty names only select from the coordinator's own repository records. Neither field affects process status or acknowledgement ordering.
