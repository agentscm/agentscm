-- requires: connected_apps
ALTER TABLE hub_devices ADD COLUMN mcp_write BOOLEAN NOT NULL DEFAULT FALSE;

CREATE TABLE hub_oauth_clients (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    redirect_uris_json TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    last_used_at BIGINT,
    expires_at BIGINT NOT NULL
);
CREATE INDEX hub_oauth_clients_expires ON hub_oauth_clients (expires_at);
