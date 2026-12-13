-- Durable archive decision for a merged PR, written in the same statement
-- that records the merge. NULL means no hold: the merge is settled.
--   pending      the merge waits for a complete PR discovery of its workspace;
--                it may still trigger archival, and is not sent to the remote.
--   open_sibling discovery confirmed an open PR for the branch that is not
--                linked to this workspace; this merge never triggers archival
--                and is not sent to the remote while that PR stays open.
ALTER TABLE pull_requests
    ADD COLUMN archive_hold TEXT CHECK (archive_hold IN ('pending', 'open_sibling'));

CREATE INDEX idx_pull_requests_archive_hold
    ON pull_requests(workspace_id) WHERE archive_hold IS NOT NULL;
