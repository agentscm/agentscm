-- requires: browser_sessions
-- requires: devices
ALTER TABLE hub_browser_sessions ADD COLUMN kind TEXT NOT NULL DEFAULT 'browser';
ALTER TABLE hub_browser_sessions ADD COLUMN device_id TEXT;
CREATE INDEX hub_browser_sessions_device ON hub_browser_sessions (device_id);
