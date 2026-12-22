# Worker turn counts

## User scenarios
1. P1 — After a worker finishes a turn I want to see the changed files and lines on my next sidebar poll. Given changes across several repositories, including untracked files, the displayed totals must match the existing comparison against each target. Reverting everything must show zero.
2. P1 — As an operator I want the worker with warm caches to perform the scan. For a complete, current result the coordinator runs zero git status commands for completion, including automatic commit checks.
3. P2 — During an upgrade I still need terminal outcomes and eventual counts. A missing or failed scan must allow the existing coordinator queue to recover the counts.

## Requirements and success criteria
- FR-001. Carry optional inputs and counts through the worker protocol. Preserve job identity, log replay and old messages.
- FR-002. Compute on exit using the job's workspace. No access to unrelated worktrees. Bound the wait for counts.
- FR-003. Make a valid result available on the next summaries read with no extra refresh. Preserve automatic commits and follow-ups.
- FR-004. Reject outdated counts after a newer mutation and prevent an older scan from overwriting them.
- FR-005. Keep the queue for local, old, interrupted or unusable results. No outcome may depend on stats success.

## Clarifications
- A finished turn includes normal nonzero exits. Synthetic failures, forced termination and reattachment without the original generation can use fallback.
- Counts are compared against the target. Automatic commit eligibility is based on uncommitted changes against HEAD, including a reversal of an earlier commit even if the target diff is empty.
- The worker runs the existing automatic commit preflight at exit. Its status determines the repositories selected for that turn. A later in-place edit in a previously clean repository can remain uncommitted until the next turn, as with an edit arriving after the former local preflight. Never rescan every tracked file on the coordinator to extend this boundary. Known mutations and changed metadata invalidate the result.
- The zero-status criterion covers the successful completion path. Independent worktree mutations, explicit user operations and safety refreshes retain their existing behavior.
- The remote finalizer has no separate remote-sync scan. Local sync stays unchanged.

No open questions.
