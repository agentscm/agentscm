-- requires: repository_scope
-- requires: handoff_lapse_untold
-- A handoff's holder is a session intent or, since #353, a Work: a session with Work holds its
-- files through the Work's reservation. `holder_intent` names either, so it loses its key to
-- hub_intents. SQLite drops a key only by rebuilding the table; nothing references it.
CREATE TABLE hub_handoffs_rebuilt (
    id TEXT PRIMARY KEY,
    repository TEXT NOT NULL,
    path TEXT NOT NULL,
    requester_token TEXT NOT NULL REFERENCES hub_agent_tokens (id),
    requester_session TEXT NOT NULL,
    holder_token TEXT NOT NULL REFERENCES hub_agent_tokens (id),
    holder_session TEXT NOT NULL,
    -- The hold asked: a session intent (`int_`) or a Work (`wrk_`).
    holder_intent TEXT NOT NULL,
    note TEXT,
    reply TEXT,
    state TEXT NOT NULL,
    holder_told INTEGER NOT NULL DEFAULT 0,
    requester_told INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    decided_at INTEGER,
    repository_scope TEXT NOT NULL DEFAULT '',
    asked_via_hub INTEGER NOT NULL DEFAULT 0,
    answered_via_hub INTEGER NOT NULL DEFAULT 0,
    answered_via_slack INTEGER NOT NULL DEFAULT 0
);
INSERT INTO hub_handoffs_rebuilt (id, repository, path, requester_token, requester_session,
    holder_token, holder_session, holder_intent, note, reply, state, holder_told, requester_told,
    created_at, decided_at, repository_scope, asked_via_hub, answered_via_hub, answered_via_slack)
SELECT id, repository, path, requester_token, requester_session, holder_token, holder_session,
    holder_intent, note, reply, state, holder_told, requester_told, created_at, decided_at,
    repository_scope, asked_via_hub, answered_via_hub, answered_via_slack
FROM hub_handoffs;
DROP TABLE hub_handoffs;
ALTER TABLE hub_handoffs_rebuilt RENAME TO hub_handoffs;
CREATE INDEX hub_handoffs_holder ON hub_handoffs (holder_token, holder_session, state);
CREATE INDEX hub_handoffs_requester ON hub_handoffs (requester_token, requester_session, state);
CREATE INDEX hub_handoffs_scope ON hub_handoffs (repository_scope, path, state);
