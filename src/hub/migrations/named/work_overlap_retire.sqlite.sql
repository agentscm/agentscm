-- requires: work_overlap
DROP TRIGGER IF EXISTS hub_work_overlap_epoch;
DROP TABLE IF EXISTS hub_work_overlap_consents;
ALTER TABLE hub_work_items DROP COLUMN overlap_epoch;
