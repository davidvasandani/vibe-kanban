-- Declared resource demand per repository (VAS-1460). Placement happens at
-- workspace creation, before any build starts, so the scheduler cannot learn a
-- workspace's needs from live load. A `heavy` repository (for example a large
-- Rust workspace) makes its workspaces avoid workers without memory headroom.
-- `expected_peak_memory_bytes` is only meaningful for heavy repositories; NULL
-- means the scheduler default.
ALTER TABLE repos ADD COLUMN resource_class TEXT NOT NULL DEFAULT 'normal'
    CHECK (resource_class IN ('normal', 'heavy'));
ALTER TABLE repos ADD COLUMN expected_peak_memory_bytes INTEGER
    CHECK (expected_peak_memory_bytes IS NULL OR expected_peak_memory_bytes > 0);
