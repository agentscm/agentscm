-- requires: coordination_source_revision
ALTER TABLE hub_coordination_responses ADD COLUMN pickup_state TEXT;
ALTER TABLE hub_coordination_responses ADD COLUMN pickup_at INTEGER;
