-- Keep existing summaries verbatim. Legacy rows have no registry ID or
-- per-window sample counts. Neither can be reconstructed from their averages.
ALTER TABLE daily_aggregates RENAME TO daily_aggregates_legacy;

CREATE TABLE daily_aggregates (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    provider TEXT NOT NULL,
    date TEXT NOT NULL,           -- YYYY-MM-DD format

    -- Aggregated primary window stats
    primary_avg_used_pct REAL,
    primary_max_used_pct REAL,
    primary_min_used_pct REAL,

    -- Aggregated secondary window stats
    secondary_avg_used_pct REAL,
    secondary_max_used_pct REAL,
    secondary_min_used_pct REAL,

    -- Aggregated tertiary window stats
    tertiary_avg_used_pct REAL,
    tertiary_max_used_pct REAL,
    tertiary_min_used_pct REAL,

    -- Cost aggregates
    total_cost_usd REAL,

    -- Sample metadata
    sample_count INTEGER NOT NULL DEFAULT 0,
    first_fetch TEXT,             -- ISO8601 timestamp of first sample
    last_fetch TEXT,              -- ISO8601 timestamp of last sample

    -- Identity (denormalized, from most recent sample)
    account_email TEXT,
    account_org TEXT,

    created_at TEXT DEFAULT (datetime('now')),

    -- A later prune may append a disjoint batch for the same account/day.
    account_id TEXT,
    primary_samples INTEGER,
    secondary_samples INTEGER,
    tertiary_samples INTEGER
);

INSERT INTO daily_aggregates (
    id, provider, date,
    primary_avg_used_pct, primary_max_used_pct, primary_min_used_pct,
    secondary_avg_used_pct, secondary_max_used_pct, secondary_min_used_pct,
    tertiary_avg_used_pct, tertiary_max_used_pct, tertiary_min_used_pct,
    total_cost_usd, sample_count, first_fetch, last_fetch,
    account_email, account_org, created_at
)
SELECT
    id, provider, date,
    primary_avg_used_pct, primary_max_used_pct, primary_min_used_pct,
    secondary_avg_used_pct, secondary_max_used_pct, secondary_min_used_pct,
    tertiary_avg_used_pct, tertiary_max_used_pct, tertiary_min_used_pct,
    total_cost_usd, sample_count, first_fetch, last_fetch,
    account_email, account_org, created_at
FROM daily_aggregates_legacy;
DROP TABLE daily_aggregates_legacy;

CREATE INDEX IF NOT EXISTS idx_aggregates_provider_date
    ON daily_aggregates(provider, date DESC);

CREATE INDEX IF NOT EXISTS idx_aggregates_date
    ON daily_aggregates(date DESC);
