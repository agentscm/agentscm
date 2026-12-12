-- Occurrence timestamp for usage observations so delayed replays attribute to occurrence day.
ALTER TABLE hub_work_model_usage ADD COLUMN occurred_at INTEGER;
CREATE INDEX hub_work_model_usage_occurred
    ON hub_work_model_usage (work, occurred_at, observation_id);
