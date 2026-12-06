-- requires: coordination_released_paths
-- The commit a replying holder pushed before releasing files, a full hex object id. NULL when the
-- reply named none, so older rows read as having no revision.
ALTER TABLE hub_coordination_responses ADD COLUMN source_revision TEXT;
