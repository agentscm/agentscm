-- requires: work_overlap_retire
-- requires: session_tool_activity
UPDATE hub_work_items SET reservation_basis = 'admitted' WHERE reservation_basis = 'retained';
DROP TABLE IF EXISTS hub_lease_clock;
ALTER TABLE hub_work_items DROP COLUMN reservation_renewed_at;
ALTER TABLE hub_work_items DROP COLUMN reservation_expires_at;
ALTER TABLE hub_work_items DROP COLUMN reservation_grace_at;
ALTER TABLE hub_sessions DROP COLUMN tool_activity_at;
ALTER TABLE hub_sessions DROP COLUMN open_calls;
ALTER TABLE hub_sessions DROP COLUMN open_call_at;
