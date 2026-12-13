# Prior knowledge — vk/931f-mark-an-issue-do

Sources searched: `wiki/` (INDEX + pages), `docs/knowledge-base/`, read-only.

## Issue status side effects (docs/knowledge-base/issue-status-side-effects.md)
- Remote mutations must be transactional and txid-covered. A status side
  effect runs on the caller's `&mut *tx`, not on a new pool connection.
- Terminal statuses are matched by **name, case-insensitively**, per project
  (`project_statuses` has no category column). Renamed Done statuses are not
  recognised. This is an accepted limitation.
- Advisory lookups degrade quietly. Lookups the decision depends on fail the
  transaction.
- Remote archive is level-triggered onto local workspaces through the UI
  reconciliation and the PR monitor. Delaying Done also delays the archive
  that Done triggers. That is intended: archive follows Done.

## Issue/workspace lifecycle (wiki/issue-workspace-lifecycle.md)
- Terminal issue transitions refresh `workspace_archive_events` (VAS-910).
  The automatic Done path should go through the same archive-event mechanism
  as today's `WorkMerged` path. Reuse `archive_active_by_issue_id` and do not
  invent a new path.
- Activity must not reopen Done. Only an archived-to-active transition reopens.
- The PR monitor discovers PRs opened outside VK and sends merged state to the
  remote server (`routes/pull_requests.rs` → `sync_status_from_pull_request`).

## Self-hosted deployment (wiki/self-hosted-deployment.md, docs/knowledge-base/responsive-deployment-identity.md)
- Each release is an immutable `build-<id>/` holding `bin/*` and
  `release.json {sha, build_id, built_at, …}`. `current` is a symlink that is
  flipped atomically, and `previous` is kept for rollback.
- The homelab deployer health-gates restarts and rolls back on failure. A
  successful deploy posts a "LIVE" ntfy message.
- Deployment identity should come from the immutable artifact. Read it once
  and treat it as optional. Do not couple per-request code to the host layout.
- CI (`release.yml`) builds one GitHub Release per main commit. `release.json`
  carries `run_url` (`https://github.com/<owner>/<repo>/actions/runs/<id>`).

## Implications for this task
- A remote binary can identify the release it belongs to from its own
  `release.json`, found by resolving `current_exe()`. The homelab module needs
  no change.
- "Live" can be modelled as surviving a settle period past the health gate,
  because a rolled-back binary is killed first.
- Add new state in new tables rather than on the `PullRequest` API type, to
  avoid changes to Electric shapes and generated types.
