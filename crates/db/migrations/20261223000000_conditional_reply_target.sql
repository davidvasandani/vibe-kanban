-- The submitted target outlives the nullable reference to a local session.
ALTER TABLE issue_comment_deliveries ADD COLUMN expected_session_id BLOB;
UPDATE issue_comment_deliveries
SET expected_session_id = session_id
WHERE expected_execution_id IS NOT NULL;
