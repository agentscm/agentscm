-- A session with Work holds its files through that Work's reservation and writes no intent (#353).
-- The files it has touched (JSON array of display specs, at most 50) are recorded here, so each
-- is checked against other holders, and compared with open pull requests, only once.
ALTER TABLE hub_sessions ADD COLUMN touched TEXT NOT NULL DEFAULT '[]';
