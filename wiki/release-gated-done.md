# Release-gated Done

Issues whose PRs target the repository this deployment ships reach **Done**
only after a release containing those merges is live, not when the PRs merge.
Code: `crates/remote/src/release_tracking/`, `crates/remote/src/db/releases.rs`,
and the `WorkMerged` / `Released` arms of `IssueRepository::sync_status_from_workflow_signal`.
Operator detail and env vars: `crates/remote/AGENTS.md` ("Release-gated Done").

## Decisions worth keeping

- **"Live" comes from the running binary, not the deployer.** The remote reads
  its own `build-<id>/release.json`, found by canonicalizing `current_exe`
  (resolving the `current` symlink). It counts as live after a settle period
  longer than the homelab health gate. A rolled-back release is restarted
  before it settles, so it never marks anything released. This avoids a new
  deployer → API credential and cross-repo sequencing. `release.json` carries
  `repository` (from `GITHUB_REPOSITORY`); older releases fall back to
  `run_url`.
- **Containment means ancestry, via GitHub compare** (`ahead`/`identical`).
  Merge timestamps are wrong for PRs into non-main bases. Only a full 40-hex
  sha counts, because compare also accepts branch and tag names. Evidence is
  stored with the verified sha and stops counting if the PR's sha changes.
- **New tables, not new `pull_requests` columns**, so the Electric shape and
  generated types are untouched.
- **Holds, not "all merged".** The release task completes only issues whose
  own merge sync was held by the release gate (`issue_release_holds`).
  Otherwise it would bypass the PR monitor's `skip_issue_sync`, the
  "discovery incomplete / unknown open sibling" hold.
- **Untracked repositories keep merge-means-Done.** Nothing would ever report
  their release. With no identity (dev, `local-build.sh`), startup clears the
  tracking table, so nothing is held forever.
- **Backfill** marks every already-merged PR released, so no Done issue
  regresses and the first pass doesn't burn the GitHub quota.

## Gotchas

- Delaying completion opens a window for later human decisions. Release-gated
  completion never overrides **Cancelled**, whichever event closes the gate.
- Every completion decision locks the issue row with `FOR NO KEY UPDATE`.
  Plain `FOR UPDATE` deadlocks with the `KEY SHARE` locks that concurrent
  PR-link inserts take through their foreign keys. Read the PR links **once**
  per decision: under READ COMMITTED an unlink can commit between two reads.
- Delete-after-lock must be **two statements**. A CTE that locks and then
  deletes shares one snapshot, so it misses rows committed while it waited.
- Background completion should hold one issue lock per transaction. Request
  paths that lock several issues must sort them, or they deadlock with each
  other.
- Unlinking deliberately takes no issue lock. Every order deadlocks with
  either PR updates (PR → issue) or issue deletion (issue → PR cascade).
- The unauthenticated GitHub quota is 60 requests/hour. Check newest first,
  cache negative answers per (PR, sha), defer failures, and treat a 403 as a
  rate limit only when `x-ratelimit-remaining: 0`.
- Remote DB tests that need the full schema cannot use `#[sqlx::test]`'s
  migrator. The Electric migration creates a cluster-wide role and grants on
  database `remote`, which collide (and race) across per-test databases.
  `db/releases.rs` has an `apply_schema` helper that applies the real files
  tolerantly.
- Any new remote migration makes `previous`-binary rollback fail, because the
  embedded sqlx migrator rejects unknown applied versions. This applies to
  every migration in this repo, not just this one.

## Contributed by

- `vk/931f-mark-an-issue-do`
