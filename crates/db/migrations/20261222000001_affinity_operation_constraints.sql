-- The demand an affinity migration was scheduled with (VAS-1460). Recorded
-- with the claim so heavy placement counts see an in-flight move to its target
-- even for a workspace placed before demand existed (whose own
-- placement_constraints is NULL until the reassignment commits it).
ALTER TABLE workspace_affinity_operations ADD COLUMN placement_constraints TEXT
    CHECK (placement_constraints IS NULL OR json_valid(placement_constraints));
-- The scheduler's account of the choice, restored when an interrupted
-- migration resumes so the committed placement keeps its explanation.
ALTER TABLE workspace_affinity_operations ADD COLUMN placement_reason TEXT;
