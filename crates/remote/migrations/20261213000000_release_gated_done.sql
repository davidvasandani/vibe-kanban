-- Release-gated Done: an issue whose PRs target a repository this deployment
-- releases reaches Done only once a live release contains every such PR.
--
-- release_tracked_repositories: maintained by the release-tracking task at
-- startup from the running binary's own release.json. A row means "PRs in
-- this repository are gated on release"; no rows means gating is off.
CREATE TABLE release_tracked_repositories (
    repository  TEXT PRIMARY KEY,           -- lowercase owner/repo
    release_sha TEXT NOT NULL,              -- sha of the running release
    live_at     TIMESTAMPTZ,                -- set once the release has settled
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- pull_request_releases: a merged PR whose merge commit is contained in a
-- release that went live. Kept out of pull_requests so the synced
-- PullRequest shape and generated types stay unchanged.
-- merge_commit_sha is the commit that was verified; the row counts only while
-- it still matches the PR's current merge commit (NULL = unconditional).
CREATE TABLE pull_request_releases (
    pull_request_id  UUID PRIMARY KEY REFERENCES pull_requests(id) ON DELETE CASCADE,
    release_sha      TEXT NOT NULL,
    merge_commit_sha TEXT,
    released_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- issue_release_holds: an issue whose merge sync found every PR merged and
-- was held only by the release gate. The release task completes exactly these
-- issues, so a merge the local PR monitor deliberately did not sync
-- (skip_issue_sync) is never completed behind its back.
CREATE TABLE issue_release_holds (
    issue_id UUID PRIMARY KEY REFERENCES issues(id) ON DELETE CASCADE,
    held_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Grandfather everything already merged: before this change a merged PR
-- already counted as done, so no existing issue regresses, and the first
-- release pass does not have to verify the whole history.
INSERT INTO pull_request_releases (pull_request_id, release_sha, merge_commit_sha, released_at)
SELECT id, 'backfill', NULL, COALESCE(merged_at, updated_at)
FROM pull_requests
WHERE status = 'merged';
