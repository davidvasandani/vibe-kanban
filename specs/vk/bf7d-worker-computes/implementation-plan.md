# Implementation plan

1. Extend dispatch and terminal evidence with optional comparison inputs and counts. Test old JSON and replay.
2. Move the database-independent calculation into the Git crate. Have the worker validate worktrees and compute off the async runtime under a bound after process exit.
3. Capture a coordinator generation when dispatching. Publish terminal data before exposing completion to summaries and guard it against queued and running refreshes. Preserve fallback when evidence or the generation is unavailable.
4. Inspect automatic commit handling separately from the stats path. Preserve commit and follow-up behavior and avoid duplicate status scans.
5. Exercise real Git worktrees, worker journal, cache races and summaries behavior. Format, review the diff with Codex, update wiki, open and merge a PR.
