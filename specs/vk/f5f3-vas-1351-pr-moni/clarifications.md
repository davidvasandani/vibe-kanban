# Clarifications

No `[NEEDS CLARIFICATION]` markers were open. Underspecified points resolved here
(no user answers were supplied; decisions follow the issue text and the technical spec):

1. **Intervals.** Active (running or <=48h) 60s; Recent (48h-14d) 10 min; Idle (>14d, or PR with no
   workspace) 1h; Archived 6h. Archived is checked, not skipped: a human can merge after archive.
2. **Budget floor.** 20% of the reported limit (default 5000 when unknown); wait until `resetAt`.
   Unknown reset after a rate-limit error: 5 min default backoff.
3. **Negative-cache scope/expiry.** Owner-level for rejected credentials, repo-level for not-found /
   no-access; cleared by any owner-token settings change; 6h backstop expiry.
4. **Schedule state** is in memory only; a restart re-checks everything once.
5. **Discovery cadence.** Active 5 min (unchanged), Recent 30 min, Idle 2h; held-merge workspaces every tick.
6. **Batch size.** 50 PRs per GraphQL request, grouped by host and credential owner.
7. **Azure DevOps** unchanged.
