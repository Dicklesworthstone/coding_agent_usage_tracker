-- Keep detected quota alerts independently of mutable usage/account metadata.
-- Private scope keys and cooldown checkpoints are never included in exports.
CREATE TABLE quota_alert_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_key TEXT NOT NULL UNIQUE,
    recorded_at_ms INTEGER NOT NULL,
    observed_at_ms INTEGER NOT NULL,
    provider TEXT NOT NULL,
    source TEXT NOT NULL,
    account TEXT,
    quota TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('threshold', 'forecast')),
    origin TEXT NOT NULL CHECK (origin IN ('watch', 'daemon')),
    document_version INTEGER NOT NULL DEFAULT 1,
    alert_json TEXT NOT NULL
);

CREATE INDEX idx_quota_alerts_time
    ON quota_alert_events(recorded_at_ms DESC, id DESC);
CREATE INDEX idx_quota_alerts_provider_time
    ON quota_alert_events(provider, recorded_at_ms DESC, id DESC);
CREATE INDEX idx_quota_alerts_account_time
    ON quota_alert_events(account, recorded_at_ms DESC, id DESC);

-- One current state per notification policy. An IMMEDIATE transaction reads,
-- evaluates, records and replaces it, so concurrent monitors cannot notify
-- from the same stale state. Every account/source/quota retains its own signal.
CREATE TABLE quota_alert_checkpoints (
    config_key TEXT PRIMARY KEY,
    updated_at_ms INTEGER NOT NULL,
    state_json TEXT NOT NULL
);
