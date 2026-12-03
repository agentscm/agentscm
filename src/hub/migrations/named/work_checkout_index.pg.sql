-- A checkout ID is known only after a coordinating Git client reports it.
ALTER TABLE hub_work_items ADD COLUMN checkout_id TEXT;
CREATE INDEX hub_work_checkout ON hub_work_items (checkout_id) WHERE checkout_id IS NOT NULL;
