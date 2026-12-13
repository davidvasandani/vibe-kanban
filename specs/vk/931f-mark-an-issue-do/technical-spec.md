# Technical spec — Mark an issue "Done" when released, not when its PR merges

Task: `vk/931f-mark-an-issue-do`

## Problem

`IssueRepository::sync_status_from_workflow_signal` (crates/remote/src/db/issues.rs)
moves an issue to **Done**, and archives its active workspaces, as soon as every
pull request linked to it is merged (`IssueWorkflowSignal::WorkMerged`). For
this self-hosted fork, a merge is not the end of the work. A change is finished
when the release that contains it is **live**: the homelab deployer has fetched
the commit's GitHub Release, flipped `current`, and passed the health gate.
Issues currently reach Done minutes to hours early. If the build or deploy
fails, they read Done for work that never shipped.

## Goal

An issue whose PRs target a *release-tracked repository* moves to Done only
after every such PR's merge commit is part of a release that has run
successfully. PRs in repositories without release tracking keep today's
behaviour (merged means Done).

## Definitions

- **Release-tracked repository**: the GitHub `owner/repo` that the running
  remote binary was released from. It comes from the binary's own
  `release.json`, using the `repository` key, or the owner/repo parsed from
  `run_url` for existing releases. `VK_RELEASE_REPOSITORY` overrides it.
- **Release SHA**: `release.json.sha` (40 hex), overridable with `VK_RELEASE_SHA`.
- **Own release.json**: `<dir of resolved current_exe>/../release.json`. On
  Linux, `current_exe()` resolves the `current` symlink, so each binary reads
  the manifest of the release it belongs to, not whatever `current` points to
  later. `VK_RELEASE_MANIFEST` overrides the path.
- **Live**: the remote process with that release SHA has stayed up for a settle
  period (`VK_RELEASE_SETTLE_SECS`, default 600s). This is longer than the
  homelab health gate. A release that is rolled back gets killed and restarted
  before its settle period ends, so it never marks anything released.
- **Released PR**: a merged PR in the tracked repository whose merge commit is
  the release SHA or one of its ancestors. GitHub's compare API checks this:
  `GET /repos/{o}/{r}/compare/{merge_sha}...{release_sha}` returns `status ∈
  {identical, ahead}`. This handles both merge-commit and squash merges.

## Design

### Storage (remote Postgres, new migration)

- `release_tracked_repositories(repository TEXT PRIMARY KEY /* lower owner/repo */,
  release_sha TEXT NOT NULL, live_at TIMESTAMPTZ, updated_at TIMESTAMPTZ)`.
  The release reconciler maintains this table. The merge path uses it to decide
  whether a PR is gated.
- `pull_request_releases(pull_request_id UUID PK REFERENCES pull_requests ON
  DELETE CASCADE, release_sha TEXT NOT NULL, released_at TIMESTAMPTZ NOT NULL)`.
  This is a separate table, so the `PullRequest` API type and Electric shapes
  stay unchanged.
- Backfill: every PR that is already merged is recorded as released at
  `merged_at` (sha `'backfill'`). Before this change those PRs already counted
  as Done, so behaviour does not regress, and there is no API storm on the
  first run.

### Merge path (`WorkMerged`)

All linked PRs merged → for each PR whose repository (parsed from its GitHub
URL) is in `release_tracked_repositories`, require a `pull_request_releases`
row. If any gated PR is unreleased → return without a status change. The issue
stays where it is, normally "In review". Otherwise → Done + archive, as today.
`sync_status_from_local_workspace_merge` has no PR and keeps current behaviour.

### Release reconciler (remote background task)

At startup it resolves the release identity. Missing identity → it logs and
clears `release_tracked_repositories`, which disables gating, and exits. With an
identity → it upserts the repo row with `live_at = NULL`, sleeps for the settle
period, then sets `live_at`, and every `VK_RELEASE_POLL_SECS` (default 300s):

1. Select merged PRs in the tracked repo that have no release row.
2. For each PR: if `merge_commit_sha` is missing, read it from
   `GET /repos/{o}/{r}/pulls/{n}`. Then compare. If included → insert a release
   row.
3. For each issue linked to a newly released PR, re-run the `WorkMerged` sync
   in a transaction. That moves the issue to Done and archives its workspaces
   if the whole gate is now satisfied.

GitHub calls are unauthenticated by default. The repository is public and the
expected volume is small: only PRs merged since the last release. Setting
`VK_RELEASE_GITHUB_TOKEN` adds a bearer token. Errors are logged and retried on
the next poll.

The merge path treats the repo as gated as soon as the row exists, even before
`live_at` is set. A PR merged during the settle period is therefore held until
the next live release includes it.

### Release metadata

`scripts/release/package.sh` adds `repository: $GITHUB_REPOSITORY` to
`release.json`. Existing releases fall back to parsing `run_url`. The homelab
module needs no changes.

## Non-goals / limits

- No new status column and no UI badge. Merged-but-unreleased issues stay in
  "In review".
- Repositories other than the one the remote was released from (for example
  homelab) are not gated.
- Local merges without a PR are not gated.
- If the deployment stops tracking, the remote clears the table at startup.
  Issues that were held move to Done on their next PR event, or by hand.

## Addendum after independent review (as shipped)

- **Release holds** (`issue_release_holds`): the merge rule writes a hold only
  when every PR is merged and the release gate is the sole blocker. The
  release task completes only held issues, so merges the PR monitor withheld
  (`skip_issue_sync`) are never completed behind its back. A skip update
  clears the holds for the PR's issues.
- **Locking**: the merge rule takes `FOR NO KEY UPDATE` on the issue for every
  signal. The release task decides one issue per transaction (no lock cycles).
  Holds are cleared only after the lock, in a separate statement.
- **Cancelled is preserved** for any release-gated completion (gated PR, an
  existing hold, or the release re-check).
- **Evidence is bound to a commit**: `pull_request_releases.merge_commit_sha`
  must still match the PR's merge sha. Only full 40-hex shas count. Missing or
  invalid shas are resolved through the pulls API by the URL's PR number, and
  only if GitHub reports the PR as merged.
- **GitHub quota**: PRs are checked newest first; negative results are cached
  per (PR, sha) for this process's release; failures are deferred 30 min; the
  pass stops on 429 or an exhausted-quota 403.
- **Startup** registers tracking before serving and fails startup if that
  write keeps failing.
- Accepted races and known limitations are listed in `crates/remote/AGENTS.md`.
