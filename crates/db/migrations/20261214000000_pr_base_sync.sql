-- Only this exact row version represents a base-only edit. A later status
-- change, hold release or re-registration must run normal issue evaluation.
ALTER TABLE pull_requests ADD COLUMN base_only_version TEXT;
