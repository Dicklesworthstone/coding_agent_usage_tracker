-- Saved credentials have their own stable IDs, independent of the observed
-- account registry. Recording a selection must not invent a usage observation.
CREATE TABLE token_account_switch_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp TEXT NOT NULL,
    provider TEXT NOT NULL,
    from_account_id TEXT,
    from_label TEXT,
    to_account_id TEXT,
    to_label TEXT,
    requested_label TEXT,
    origin TEXT NOT NULL,
    operation TEXT NOT NULL,
    trigger_type TEXT NOT NULL,
    trigger_details TEXT,
    status TEXT NOT NULL CHECK (status IN ('pending', 'succeeded', 'failed')),
    failure_code TEXT,
    completed_at TEXT
);

CREATE INDEX idx_token_switch_provider_time
    ON token_account_switch_log(provider, timestamp DESC, id DESC);
CREATE INDEX idx_token_switch_time
    ON token_account_switch_log(timestamp DESC, id DESC);
