-- Numeric revisions can collide after restoring or replacing a history file.
-- Every distinct committed scope state also receives an opaque random token.
ALTER TABLE session_usage_scopes
ADD COLUMN revision_token TEXT NOT NULL DEFAULT '';

UPDATE session_usage_scopes
SET revision_token = lower(hex(randomblob(16)));
