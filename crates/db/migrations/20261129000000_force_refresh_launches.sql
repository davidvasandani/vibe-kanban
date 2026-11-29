-- Claim once before starting the agent. A lost acknowledgement must never
-- turn a browser retry into a second investigation workspace.
CREATE TABLE force_refresh_launches (
    incident_id BLOB PRIMARY KEY NOT NULL,
    workspace_id BLOB NOT NULL UNIQUE,
    accepted INTEGER NOT NULL DEFAULT 0,
    linked INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX force_refresh_launches_created_at ON force_refresh_launches(created_at);

-- A deleted workspace still counts as an accepted launch. The insert and
-- queue transition are atomic, so rollback also rolls back this receipt.
CREATE TRIGGER force_refresh_workspace_accepted AFTER INSERT ON workspaces
WHEN EXISTS (SELECT 1 FROM force_refresh_launches WHERE workspace_id = NEW.id)
BEGIN
    UPDATE force_refresh_launches SET accepted = 1 WHERE workspace_id = NEW.id;
END;
