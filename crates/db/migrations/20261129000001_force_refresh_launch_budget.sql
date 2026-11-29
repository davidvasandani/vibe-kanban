ALTER TABLE force_refresh_launches ADD COLUMN accepted_at TEXT;
UPDATE force_refresh_launches SET accepted_at = created_at WHERE accepted = 1;
CREATE INDEX force_refresh_launches_accepted_at ON force_refresh_launches(accepted_at);

DROP TRIGGER force_refresh_workspace_accepted;
CREATE TRIGGER force_refresh_workspace_accepted AFTER INSERT ON workspaces
WHEN EXISTS (SELECT 1 FROM force_refresh_launches WHERE workspace_id = NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'force_refresh_launch_budget')
    WHERE (SELECT COUNT(*) FROM force_refresh_launches
           WHERE accepted_at > datetime('now', '-1 hour')) >= 20;
    UPDATE force_refresh_launches SET accepted = 1, accepted_at = CURRENT_TIMESTAMP
    WHERE workspace_id = NEW.id;
END;
