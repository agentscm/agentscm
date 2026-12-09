-- requires: work_overlap
DROP TRIGGER IF EXISTS hub_work_overlap_epoch ON hub_work_items;
DROP FUNCTION IF EXISTS hub_work_overlap_epoch_update();
DROP TABLE IF EXISTS hub_work_overlap_consents;
ALTER TABLE hub_work_items DROP COLUMN IF EXISTS overlap_epoch;
