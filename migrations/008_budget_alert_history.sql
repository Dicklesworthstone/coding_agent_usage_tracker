-- Dollar and quota budget alerts have a separate typed history. Existing quota
-- alert exports retain their format and meaning.
CREATE TABLE budget_alert_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    detected_at_s INTEGER NOT NULL,
    detected_at_ns INTEGER NOT NULL CHECK (detected_at_ns >= 0 AND detected_at_ns < 1000000000),
    provider TEXT,
    providers_json TEXT NOT NULL CHECK (json_valid(providers_json) AND json_type(providers_json) = 'array'),
    account TEXT,
    health TEXT NOT NULL CHECK (health IN ('warning', 'exceeded', 'unknown')),
    origin TEXT NOT NULL CHECK (origin IN ('watch', 'daemon')),
    document_version INTEGER NOT NULL DEFAULT 1,
    alert_json TEXT NOT NULL
);

CREATE INDEX idx_budget_alerts_time
    ON budget_alert_events(detected_at_s DESC, detected_at_ns DESC, id DESC);
CREATE INDEX idx_budget_alerts_provider_time
    ON budget_alert_events(provider, detected_at_s DESC, detected_at_ns DESC, id DESC);
CREATE INDEX idx_budget_alerts_account_time
    ON budget_alert_events(account, detected_at_s DESC, detected_at_ns DESC, id DESC);

-- The namespace hashes the canonical budget configuration path. Checkpoints
-- contain only identity hashes, signal state and a monotonic report clock.
CREATE TABLE budget_alert_checkpoints (
    config_key TEXT PRIMARY KEY,
    document_version INTEGER NOT NULL DEFAULT 1,
    state_json TEXT NOT NULL
);
