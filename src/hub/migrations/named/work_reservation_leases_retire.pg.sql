-- requires: work_overlap_retire
-- requires: session_tool_activity
UPDATE hub_work_items SET reservation_basis = 'admitted' WHERE reservation_basis = 'retained';
DROP TABLE IF EXISTS hub_lease_clock;
ALTER TABLE hub_work_items
    DROP COLUMN IF EXISTS reservation_renewed_at,
    DROP COLUMN IF EXISTS reservation_expires_at,
    DROP COLUMN IF EXISTS reservation_grace_at;
ALTER TABLE hub_sessions
    DROP COLUMN IF EXISTS tool_activity_at,
    DROP COLUMN IF EXISTS open_calls,
    DROP COLUMN IF EXISTS open_call_at;
