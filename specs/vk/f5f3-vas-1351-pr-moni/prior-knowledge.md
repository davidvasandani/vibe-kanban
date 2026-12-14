# Prior knowledge: PR monitor rate-limit (VAS-1351)

Searched `wiki/INDEX.md` and grepped `wiki/*.md` for pr_monitor / rate limit /
discover / poll. No page covers GitHub API budget or PR-poll cadence (first task on
this topic). Relevant pages:

- `wiki/github-owner-token-routing.md`
  - Server-side `gh` calls get **per-request credentials** (`resolve_for_urls` /
    `resolve_for_repo`); the owner-token table is re-read on every call, only `op://`
    resolutions are cached (60s) and `invalidate_cache()` runs on every Settings
    create/update/delete -> use it as the "token changed" signal for the auth
    negative cache.
  - Auth failures are attributed ("the X org token was rejected") with the original
    stderr kept, so 403 still classifies as `InsufficientPermissions`.
  - Fail closed: an unreadable configured token never falls back to another identity.
  - The health probe uses `GET /rate_limit` (free) - a precedent for reading budget
    without cost; Enterprise hosts keep ambient creds (group by host).
  - Never `Debug` a `Command` (prints env incl. token).
  - GitHub App installation tokens are minted per row; budget is per installation then,
    so key rate budgets by credential identity, not just owner.
- `wiki/issue-workspace-lifecycle.md`, `wiki/release-gated-done.md`
  - The PR monitor's merge detection drives archive holds, `skip_issue_sync` and
    release-gated Done. `record_merge` writes merge + hold in one statement; discovery
    decides held merges later. Do not change those semantics; archived-workspace PRs
    still need an (infrequent) check because a human can merge them.
  - Held-merge workspaces must be retried every tick (correctness) - keep them exempt
    from tier slowdown, but not from the rate budget.
- `wiki/vk-pollers.md` - unrelated (agent pollers), but names the repo's convention for
  polling loops; no shared code.
- Code facts (CLAUDE.md / repo): idle definition = `workspace_summary::git_status_idle_after`
  (14d) with `last_workspace_activity`; `sqlx` offline cache means new DB queries should
  use runtime `query_as` (as `github_owner_tokens` does) or require `pnpm run prepare-db`.
- Pitfall found while reading: `GitHubProvider::get_pr_status` retries 3x with backon
  on any retryable error, including rate-limit text, multiplying calls when throttled.
