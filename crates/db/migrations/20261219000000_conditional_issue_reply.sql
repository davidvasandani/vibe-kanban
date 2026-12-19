-- NULL preserves existing UI and MCP delivery semantics.
ALTER TABLE issue_comment_deliveries ADD COLUMN expected_execution_id BLOB;
ALTER TABLE issue_comment_deliveries ADD COLUMN expected_message TEXT;
