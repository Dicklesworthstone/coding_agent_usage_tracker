-- Retained local billing receipts are isolated by provider and exact source
-- roots. They contain sanitized accounting data, never transcript content or
-- the credentials active when a scan happens.
CREATE TABLE session_usage_scopes (
    scope_key TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    roots_json TEXT NOT NULL CHECK (json_valid(roots_json) AND json_type(roots_json) = 'array'),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    issues_json TEXT NOT NULL CHECK (json_valid(issues_json) AND json_type(issues_json) = 'array'),
    issue_sources_json TEXT NOT NULL CHECK (json_valid(issue_sources_json) AND json_type(issue_sources_json) = 'array')
);

CREATE TABLE session_usage_archive (
    scope_key TEXT NOT NULL REFERENCES session_usage_scopes(scope_key) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    document_version INTEGER NOT NULL DEFAULT 1,
    usage_json TEXT NOT NULL CHECK (json_valid(usage_json) AND json_type(usage_json) = 'object'),
    PRIMARY KEY (scope_key, session_id)
);

CREATE INDEX idx_session_usage_scopes_provider ON session_usage_scopes(provider);
