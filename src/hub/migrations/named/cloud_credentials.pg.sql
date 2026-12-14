-- requires: connected_apps
-- Credential kind ('computer', 'cloud', 'app') and optional JSON array of allowed owner/name repositories.
ALTER TABLE hub_devices ADD COLUMN kind TEXT NOT NULL DEFAULT 'computer';
ALTER TABLE hub_devices ADD COLUMN allowed_repositories TEXT;
