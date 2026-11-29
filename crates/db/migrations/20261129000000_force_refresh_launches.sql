-- Claim once before starting the agent. A lost acknowledgement must never
-- turn a browser retry into a second investigation workspace.
CREATE TABLE force_refresh_launches (
    incident_id BLOB PRIMARY KEY NOT NULL,
    workspace_id BLOB NOT NULL UNIQUE,
    linked INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX force_refresh_launches_created_at ON force_refresh_launches(created_at);
