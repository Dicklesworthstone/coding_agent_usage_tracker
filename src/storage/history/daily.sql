-- Each part represents a disjoint set of observations for one account and UTC day.
WITH parts AS (
    SELECT date(fetched_at) AS day, account_id, account_email, account_org,
           AVG(primary_used_pct) AS avg_used, COUNT(primary_used_pct) AS weight,
           MAX(primary_used_pct) AS max_used, MAX(cost_today_usd) AS cost,
           0 AS legacy_cost, 0 AS unknown_cost
    FROM usage_snapshots
    WHERE provider = ?1
      AND fetched_at >= date(?2, '-1 day') AND fetched_at < date(?3, '+2 days')
      AND julianday(fetched_at) BETWEEN julianday(?2) AND julianday(?3)
      AND (?4 IS NULL
           OR (?5 IS NOT NULL AND account_id = ?5)
           OR (?5 IS NULL AND account_id IS NULL AND account_email = ?4))
      AND (?6 IS NULL OR date(fetched_at) > ?6)
    GROUP BY day, account_id, account_email, account_org

    UNION ALL

    SELECT date, account_id, account_email, account_org, primary_avg_used_pct,
           CASE WHEN primary_samples IS NOT NULL THEN primary_samples
                WHEN primary_avg_used_pct IS NULL THEN 0
                WHEN sample_count = 1 THEN 1 END,
           primary_max_used_pct, total_cost_usd,
           primary_samples IS NULL AND total_cost_usd IS NOT NULL,
           primary_samples IS NULL AND sample_count <> 1 AND total_cost_usd IS NOT NULL
    FROM daily_aggregates
    WHERE provider = ?1 AND date BETWEEN date(?2) AND date(?3)
      AND (?4 IS NULL
           OR (?5 IS NOT NULL AND account_id = ?5)
           OR (?5 IS NULL AND account_id IS NULL AND account_email = ?4))
      AND (?6 IS NULL OR date > ?6)
), usage AS (
    SELECT day,
           CASE WHEN COUNT(weight) = COUNT(*)
                  THEN SUM(avg_used * weight) / NULLIF(SUM(weight), 0)
                -- A legacy average has no denominator. It remains exact on
                -- its own or when the other observations have the same average.
                WHEN MIN(avg_used) = MAX(avg_used) THEN MAX(avg_used) END AS avg_used,
           MAX(max_used) AS max_used,
           MAX(unknown_cost) AS unknown_cost,
           -- Legacy sums of cumulative daily readings cannot be reconstructed.
           -- Even a single old reading has no registry ID to match to new costs.
           MAX(legacy_cost) AND COUNT(cost) > 1 AS ambiguous_cost
    FROM parts GROUP BY day
), account_costs AS (
    SELECT day, MAX(cost) AS peak FROM parts
    GROUP BY day, account_id,
             CASE WHEN account_id IS NULL THEN account_email END,
             CASE WHEN account_id IS NULL THEN account_org END
), costs AS (
    SELECT day, SUM(peak) AS total FROM account_costs GROUP BY day
)
SELECT day, avg_used, max_used,
       CASE WHEN NOT unknown_cost AND NOT ambiguous_cost THEN total END
FROM usage JOIN costs USING (day)
ORDER BY day
LIMIT ?7
