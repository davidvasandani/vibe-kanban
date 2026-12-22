# Findings

ExecutionDispatch supplies the authorized root. The worker already journals TerminalEvidence and the tracker receives it before recording completion. Remote finalization currently scans twice for automatic commits in addition to scheduling stats. GitCli::diff_status already sees the entries needed for that decision. Target totals cannot substitute for that signal. The cache generation must outlive slot pruning and be captured before dispatch because the journal can be delayed.
