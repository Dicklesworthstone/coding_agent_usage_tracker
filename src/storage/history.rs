//! Usage history storage layer.
//!
//! Provides persistence for usage snapshots and query helpers for historical
//! analysis. Built on top of the usage history schema and migrations.
//!
//! ## Retention Policy
//!
//! History is retained indefinitely by default. Users may opt into:
//! - **Detailed retention**: Expiration or compaction after a configured number of days
//! - **Aggregate retention**: Expiration of daily summaries after a configured age
//! - **Size limit**: Oldest-first cleanup when a configured database cap is exceeded
//!
//! Use `HistoryStore::prune()` or `maybe_prune()` to enforce the policy.

pub(crate) mod export;

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, Row, params};
use serde::{Deserialize, Serialize};

use crate::core::models::{ProviderPayload, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::history_schema::{cleanup_old_snapshots, configure_wal, run_migrations};
use crate::storage::multi_account::{
    Account, MultiAccountDb, NewUsageSnapshot, SnapshotTrigger, StoredUsageSnapshot,
    UsageSnapshotRecord,
};

/// Default retention for detailed snapshots: unlimited.
pub const DEFAULT_DETAILED_RETENTION_DAYS: Option<i64> = None;

/// Default retention for daily aggregates: unlimited.
pub const DEFAULT_AGGREGATE_RETENTION_DAYS: Option<i64> = None;

/// Default maximum database size: unlimited.
pub const DEFAULT_MAX_SIZE_BYTES: Option<u64> = None;

/// Default minimum interval between prunes (hours).
pub const DEFAULT_PRUNE_INTERVAL_HOURS: i64 = 24;

/// Retention policy configuration.
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// Days to keep detailed snapshots, or `None` to retain them indefinitely.
    pub detailed_retention_days: Option<i64>,
    /// Days to keep daily aggregates, or `None` to retain them indefinitely.
    pub aggregate_retention_days: Option<i64>,
    /// Maximum database size in bytes, or `None` for no size-based deletion.
    pub max_size_bytes: Option<u64>,
    /// Aggregate detailed snapshots before deleting them. Disabled by default.
    pub compaction_enabled: bool,
    /// Minimum hours between automatic prune runs.
    pub prune_interval_hours: i64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            detailed_retention_days: DEFAULT_DETAILED_RETENTION_DAYS,
            aggregate_retention_days: DEFAULT_AGGREGATE_RETENTION_DAYS,
            max_size_bytes: DEFAULT_MAX_SIZE_BYTES,
            compaction_enabled: false,
            prune_interval_hours: DEFAULT_PRUNE_INTERVAL_HOURS,
        }
    }
}

impl RetentionPolicy {
    /// Opt into compaction after the given number of detailed retention days.
    #[must_use]
    pub const fn with_detailed_days(mut self, days: i64) -> Self {
        self.detailed_retention_days = Some(days);
        self.compaction_enabled = true;
        self
    }

    /// Create a policy with custom aggregate retention days.
    #[must_use]
    pub const fn with_aggregate_days(mut self, days: i64) -> Self {
        self.aggregate_retention_days = Some(days);
        self
    }

    /// Create a policy with custom max size.
    #[must_use]
    pub const fn with_max_size(mut self, bytes: u64) -> Self {
        self.max_size_bytes = Some(bytes);
        self
    }

    /// Validate the policy configuration.
    ///
    /// # Errors
    /// Returns an error if a configured retention interval is non-positive or
    /// outside the timestamp range, detailed retention exceeds aggregate
    /// retention, compaction has no age threshold, or a configured size is zero.
    pub fn validate(&self) -> Result<()> {
        for (name, days) in [
            ("Detailed", self.detailed_retention_days),
            ("Aggregate", self.aggregate_retention_days),
        ] {
            if let Some(days) = days
                && (days <= 0
                    || Duration::try_days(days)
                        .and_then(|duration| Utc::now().checked_sub_signed(duration))
                        .is_none())
            {
                return Err(CautError::Config(format!(
                    "{name} retention days must be positive and within the supported timestamp range"
                )));
            }
        }
        if let (Some(detailed), Some(aggregate)) =
            (self.detailed_retention_days, self.aggregate_retention_days)
            && detailed > aggregate
        {
            return Err(CautError::Config(
                "Detailed retention must not exceed aggregate retention".to_string(),
            ));
        }
        if self.compaction_enabled && self.detailed_retention_days.is_none() {
            return Err(CautError::Config(
                "Compaction requires a detailed retention interval".to_string(),
            ));
        }
        if self.max_size_bytes == Some(0) {
            return Err(CautError::Config(
                "Max size must be greater than 0".to_string(),
            ));
        }
        if self.prune_interval_hours <= 0 {
            return Err(CautError::Config(
                "Prune interval must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }
}

/// Result of a prune operation.
#[derive(Debug, Clone, Default)]
pub struct PruneResult {
    /// Number of detailed snapshots deleted.
    pub detailed_deleted: usize,
    /// Number of retained session billing receipts deleted.
    pub session_receipts_deleted: usize,
    /// Number of daily aggregates created.
    pub aggregates_created: usize,
    /// Number of old aggregates deleted.
    pub aggregates_deleted: usize,
    /// Approximate bytes freed.
    pub bytes_freed: u64,
    /// Duration of the prune operation.
    pub duration_ms: u64,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Whether size limit triggered additional cleanup.
    pub size_limit_triggered: bool,
}

/// History database access layer.
pub struct HistoryStore {
    conn: Connection,
}

/// A bounded page of retained observations, including complete quota documents.
pub(crate) struct HistoryObservation {
    pub record: StoredSnapshot,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    pub usage: StoredUsageSnapshot,
}

/// Keyset pagination preserves observation order without walking old pages.
pub(crate) struct HistoryPageQuery<'a> {
    pub provider: Option<Provider>,
    pub account: Option<&'a str>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub before: Option<(DateTime<Utc>, i64)>,
    pub limit: u16,
}

pub(crate) struct DailyHistoryQuery<'a> {
    pub provider: Provider,
    pub account: Option<&'a str>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub after: Option<NaiveDate>,
    pub limit: u32,
}

/// Resolved identity for comparing an exact selector across paginated reads.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum HistoryAccountIdentity {
    Registered { account_id: String },
    Legacy { organization: Option<String> },
    Missing,
}

/// A registered account's latest observation with its user-facing label.
///
/// The serialized form adds `label` to the snapshot fields without exposing
/// internal identity keys, credential hashes, or other registry metadata.
#[derive(Debug, Clone, Serialize)]
pub struct AccountUsageSummary {
    pub label: Option<String>,
    #[serde(flatten)]
    pub latest: UsageSnapshotRecord,
    /// Complete provider usage, or the available fields from a legacy row.
    pub usage: UsageSnapshot,
    /// False when the stored row lacks a complete usage document.
    pub usage_complete: bool,
}

impl HistoryStore {
    /// Query recorded quota alerts or transactionally update monitor state on
    /// the same database connection used for usage observations.
    #[must_use]
    pub const fn alert_history(&self) -> crate::storage::alerts::AlertHistory<'_> {
        crate::storage::alerts::AlertHistory::new(&self.conn)
    }

    /// Read budget detections or update their durable transition checkpoint.
    #[must_use]
    pub const fn budget_history(&self) -> crate::storage::budget_alerts::BudgetHistory<'_> {
        crate::storage::budget_alerts::BudgetHistory::new(&self.conn)
    }

    /// Access the account selection audit without exposing credential storage.
    pub(crate) const fn switch_history(&self) -> crate::storage::switches::SwitchHistory<'_> {
        crate::storage::switches::SwitchHistory::new(&self.conn)
    }

    /// Create or open a history database at the given path.
    ///
    /// # Errors
    /// Returns an error if the parent directory cannot be created, the database
    /// cannot be opened, or schema migrations fail.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open(path)
            .map_err(|e| CautError::Other(anyhow::anyhow!("open history db: {e}")))?;

        // WAL lets the daemon and CLI read and write concurrently. The mode is
        // persistent per file, and must be set outside a transaction, so it is
        // applied here rather than in a migration.
        configure_wal(&conn).map_err(|e| CautError::Other(anyhow::anyhow!("enable WAL: {e}")))?;

        run_migrations(&mut conn)?;

        Ok(Self { conn })
    }

    /// Inspect one consistent history snapshot without creating directories,
    /// changing journal mode, or applying migrations. Missing storage is empty.
    pub(crate) fn open_read_only(path: &Path) -> Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| CautError::Other(anyhow::anyhow!("read history db: {error}")))?;
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|error| CautError::Other(anyhow::anyhow!("begin history read: {error}")))?;
        Ok(Some(Self { conn }))
    }

    /// Read at most `limit` rows from retained detailed history. All selectors
    /// are bound parameters, and the same read transaction supplies documents.
    pub(crate) fn observation_page(
        &self,
        query: &HistoryPageQuery<'_>,
    ) -> Result<Vec<HistoryObservation>> {
        if query.from > query.to || query.limit == 0 {
            return Err(CautError::Config("Invalid history page bounds".into()));
        }
        let account_id = match (query.provider, query.account) {
            (Some(provider), Some(account)) => self.resolve_history_account(provider, account)?,
            (None, Some(_)) => {
                return Err(CautError::Config(
                    "An account history filter requires a single provider".into(),
                ));
            }
            (_, None) => None,
        };
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT s.id, s.provider, s.fetched_at, s.source,
                    s.primary_used_pct, s.primary_window_minutes, s.primary_resets_at,
                    s.secondary_used_pct, s.secondary_window_minutes, s.secondary_resets_at,
                    s.tertiary_used_pct, s.tertiary_window_minutes, s.tertiary_resets_at,
                    s.cost_today_usd, s.cost_mtd_usd, s.credits_remaining,
                    s.account_email, s.account_org, s.fetch_duration_ms, s.created_at,
                    s.account_id, a.label
                 FROM usage_snapshots s LEFT JOIN accounts a ON a.id = s.account_id
                 WHERE (?1 IS NULL OR s.provider = ?1)
                   AND s.fetched_at >= date(?2, '-1 day')
                   AND s.fetched_at < date(?3, '+2 days')
                   AND julianday(s.fetched_at) BETWEEN julianday(?2) AND julianday(?3)
                   AND (?4 IS NULL
                     OR (?5 IS NOT NULL AND s.account_id = ?5)
                     OR (?5 IS NULL AND s.account_id IS NULL AND s.account_email = ?4))
                   AND (?6 IS NULL OR julianday(s.fetched_at) < julianday(?6)
                     OR (julianday(s.fetched_at) = julianday(?6) AND s.id < ?7))
                 ORDER BY julianday(s.fetched_at) DESC, s.id DESC LIMIT ?8",
            )
            .map_err(|error| CautError::Other(anyhow::anyhow!("prepare history page: {error}")))?;
        let indexed = stmt
            .query_map(
                params![
                    query.provider.map(Provider::cli_name),
                    query.from.to_rfc3339(),
                    query.to.to_rfc3339(),
                    query.account,
                    account_id,
                    query.before.map(|(at, _)| at.to_rfc3339()),
                    query.before.map(|(_, id)| id),
                    query.limit,
                ],
                |row| {
                    Ok((
                        map_row(row)?,
                        row.get::<_, Option<String>>(20)?,
                        row.get::<_, Option<String>>(21)?,
                    ))
                },
            )
            .map_err(|error| CautError::Other(anyhow::anyhow!("query history page: {error}")))?;
        indexed
            .map(|row| {
                let (record, account_id, account_label) = row.map_err(|error| {
                    CautError::Other(anyhow::anyhow!("read history page: {error}"))
                })?;
                let usage = self.get_usage_snapshot(record.id)?.ok_or_else(|| {
                    CautError::Config(format!("History observation {} is missing", record.id))
                })?;
                Ok(HistoryObservation {
                    record,
                    account_id,
                    account_label,
                    usage,
                })
            })
            .collect()
    }

    /// Open an in-memory history database (for testing).
    ///
    /// # Errors
    /// Returns an error if the in-memory database cannot be opened or migrations fail.
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()
            .map_err(|e| CautError::Other(anyhow::anyhow!("open in-memory db: {e}")))?;

        run_migrations(&mut conn)?;

        Ok(Self { conn })
    }

    /// Record a complete usage snapshot for a provider.
    ///
    /// # Errors
    /// Returns an error if the snapshot cannot be serialized or inserted.
    pub fn record_snapshot(&self, snapshot: &UsageSnapshot, provider: &Provider) -> Result<i64> {
        let indexed = NewUsageSnapshot {
            provider: provider.cli_name().to_string(),
            source: "unknown".to_string(),
            ..NewUsageSnapshot::default()
        };
        MultiAccountDb::new(&self.conn).insert_snapshot_with_usage(&indexed, snapshot)
    }

    /// Record a provider payload and its account in one transaction.
    ///
    /// Unlike a bare snapshot, the payload supplies the actual fetch source,
    /// credit balance and display account. Local accounts are identified by
    /// email and organization; unidentified results remain unassociated.
    ///
    /// # Errors
    /// Returns an error if account registration, insertion, or commit fails.
    pub fn record_payload(
        &self,
        payload: &ProviderPayload,
        trigger: SnapshotTrigger,
    ) -> Result<i64> {
        self.record_fetch(payload, trigger, None, None)
    }

    /// Record a fetched payload using a stable token-store ID when selected.
    ///
    /// Token IDs keep accounts separate even if the provider omits identity,
    /// two tokens share an email, or the user renames a label. No token or
    /// other credential content is stored. Account changes roll back if the
    /// snapshot fails, so the registry cannot get ahead of recorded history.
    ///
    /// # Errors
    /// Returns an error if the provider is invalid or any database write fails.
    pub fn record_fetch(
        &self,
        payload: &ProviderPayload,
        trigger: SnapshotTrigger,
        token_account_id: Option<&str>,
        duration_ms: Option<i64>,
    ) -> Result<i64> {
        let provider = Provider::from_cli_name(&payload.provider)?;
        let transaction = self
            .conn
            .unchecked_transaction()
            .map_err(|e| CautError::Other(anyhow::anyhow!("begin snapshot: {e}")))?;
        let db = MultiAccountDb::new(&transaction);
        let mut snapshot = NewUsageSnapshot::from_payload(payload, trigger);
        snapshot.provider = provider.cli_name().to_string();
        if let Some(account) = observed_account(provider, payload, token_account_id) {
            let id = db.upsert_account(&account)?;
            if trigger == SnapshotTrigger::Switch
                && token_account_id.is_none()
                && account.email.starts_with("identity:")
            {
                db.log_observed_switch(provider.cli_name(), &id, payload.usage.updated_at)?;
            }
            snapshot.account_id = Some(id);
        }
        snapshot.fetch_duration_ms = duration_ms;
        let id = db.insert_snapshot_with_usage(&snapshot, &payload.usage)?;
        transaction
            .commit()
            .map_err(|e| CautError::Other(anyhow::anyhow!("commit snapshot: {e}")))?;
        Ok(id)
    }

    /// Read the complete usage associated with an existing history row.
    ///
    /// Legacy rows return only their available indexed fields and explicitly
    /// report `complete: false`. An unknown row ID returns `None`.
    ///
    /// # Errors
    /// Returns an error for a malformed document, invalid timestamp or database query.
    pub fn get_usage_snapshot(&self, snapshot_id: i64) -> Result<Option<StoredUsageSnapshot>> {
        MultiAccountDb::new(&self.conn).get_usage_snapshot(snapshot_id)
    }

    /// Latest observation for each registered account, ordered by provider
    /// and account. Anonymous observations and credential metadata are not
    /// exposed; an account's old observation remains visible after a switch.
    ///
    /// # Errors
    /// Returns an error if the account or snapshot query fails.
    pub fn get_account_summaries(&self) -> Result<Vec<AccountUsageSummary>> {
        let db = MultiAccountDb::new(&self.conn);
        let mut summaries = Vec::new();
        for account in db.list_all_accounts(None)? {
            if let Some(snapshot) = db.get_latest_snapshot(&account.id)? {
                let Some(stored) = db.get_usage_snapshot(snapshot.id)? else {
                    // A concurrent retention pass may remove the row between reads.
                    continue;
                };
                summaries.push(AccountUsageSummary {
                    label: account.label,
                    latest: snapshot,
                    usage: stored.usage,
                    usage_complete: stored.complete,
                });
            }
        }
        Ok(summaries)
    }

    /// Get snapshots for a provider within a time range.
    ///
    /// # Errors
    /// Returns an error if the time range is invalid (`from > to`) or the query fails.
    pub fn get_snapshots(
        &self,
        provider: &Provider,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<StoredSnapshot>> {
        if from > to {
            return Err(CautError::Config(
                "Time range start must be before end".to_string(),
            ));
        }

        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT \
                id, provider, fetched_at, source, \
                primary_used_pct, primary_window_minutes, primary_resets_at, \
                secondary_used_pct, secondary_window_minutes, secondary_resets_at, \
                tertiary_used_pct, tertiary_window_minutes, tertiary_resets_at, \
                cost_today_usd, cost_mtd_usd, credits_remaining, \
                account_email, account_org, fetch_duration_ms, created_at \
            FROM usage_snapshots \
            WHERE provider = ?1 AND fetched_at BETWEEN ?2 AND ?3 \
            ORDER BY fetched_at DESC",
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare select: {e}")))?;

        let rows = stmt
            .query_map(
                params![provider.cli_name(), from.to_rfc3339(), to.to_rfc3339()],
                map_row,
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("query snapshots: {e}")))?;

        let mut snapshots = Vec::new();
        for row in rows {
            snapshots.push(row.map_err(|e| CautError::Other(anyhow::anyhow!("map row: {e}")))?);
        }

        Ok(snapshots)
    }

    /// Read daily trends from a consistent snapshot of both retention tiers.
    pub(crate) fn daily_history(
        &self,
        provider: Provider,
        account: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DailyUsage>> {
        // Resolve labels and legacy emails in the same database snapshot as
        // the readings. An overlapping rename cannot retarget this chart.
        let _transaction = self.conn.unchecked_transaction().map_err(|error| {
            CautError::Other(anyhow::anyhow!("begin daily history read: {error}"))
        })?;
        let account_id = account
            .map(|selector| self.require_history_account(provider, selector))
            .transpose()?
            .flatten();
        self.read_daily_history(
            &DailyHistoryQuery {
                provider,
                account,
                from,
                to,
                after: None,
                limit: u32::MAX,
            },
            account_id.as_deref(),
        )
    }

    /// Read a bounded run of UTC daily summaries from both retention tiers.
    pub(crate) fn daily_history_page(
        &self,
        query: &DailyHistoryQuery<'_>,
    ) -> Result<Vec<DailyUsage>> {
        let account_id = query
            .account
            .map(|account| self.resolve_history_account(query.provider, account))
            .transpose()?
            .flatten();
        self.read_daily_history(query, account_id.as_deref())
    }

    fn read_daily_history(
        &self,
        query: &DailyHistoryQuery<'_>,
        account_id: Option<&str>,
    ) -> Result<Vec<DailyUsage>> {
        if query.from > query.to || query.limit == 0 {
            return Err(CautError::Config(
                "Invalid daily history page bounds".into(),
            ));
        }
        let mut stmt = self
            .conn
            .prepare_cached(include_str!("history/daily.sql"))
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare daily history: {e}")))?;
        let rows = stmt
            .query_map(
                params![
                    query.provider.cli_name(),
                    query.from.to_rfc3339(),
                    query.to.to_rfc3339(),
                    query.account,
                    account_id,
                    query.after.map(|date| date.to_string()),
                    query.limit,
                ],
                |row| {
                    let day: String = row.get(0)?;
                    let date = NaiveDate::parse_from_str(&day, "%Y-%m-%d").map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                    Ok(DailyUsage {
                        date,
                        average: row.get(1)?,
                        maximum: row.get(2)?,
                        cost: row.get(3)?,
                    })
                },
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("query daily history: {e}")))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(|e| CautError::Other(anyhow::anyhow!("read daily history: {e}")))
    }

    /// Get history for exactly one account, with no provider-wide fallback.
    ///
    /// `account` may be the registry ID, its stable key, or the payload's
    /// display label. A missing match returns no rows. `None` selects only
    /// genuinely anonymous rows, never identified accounts. Legacy rows can
    /// be selected by their exact email when no registry account matches.
    ///
    /// # Errors
    /// Returns an error for an invalid range, ambiguous account label, or a
    /// database query failure. Ambiguous labels never combine account usage.
    pub fn get_snapshots_for_account(
        &self,
        provider: &Provider,
        account: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<StoredSnapshot>> {
        if from > to {
            return Err(CautError::Config(
                "Time range start must be before end".to_string(),
            ));
        }
        let account_id = account
            .map(|account| self.resolve_history_account(*provider, account))
            .transpose()?
            .flatten();
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT id, provider, fetched_at, source,
                primary_used_pct, primary_window_minutes, primary_resets_at,
                secondary_used_pct, secondary_window_minutes, secondary_resets_at,
                tertiary_used_pct, tertiary_window_minutes, tertiary_resets_at,
                cost_today_usd, cost_mtd_usd, credits_remaining,
                account_email, account_org, fetch_duration_ms, created_at
             FROM usage_snapshots
             WHERE provider = ?1 AND fetched_at BETWEEN ?2 AND ?3
               AND ((?4 IS NOT NULL AND account_id = ?4)
                 OR (?4 IS NULL AND ?5 IS NOT NULL AND account_id IS NULL AND account_email = ?5)
                 OR (?4 IS NULL AND ?5 IS NULL AND account_id IS NULL AND account_email IS NULL))
             ORDER BY fetched_at DESC, id DESC",
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare account history: {e}")))?;
        let rows = statement
            .query_map(
                params![
                    provider.cli_name(),
                    from.to_rfc3339(),
                    to.to_rfc3339(),
                    account_id,
                    account,
                ],
                map_row,
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("query account history: {e}")))?;
        rows.map(|row| {
            row.map_err(|e| CautError::Other(anyhow::anyhow!("read account history: {e}")))
        })
        .collect()
    }

    pub(crate) fn resolve_history_account(
        &self,
        provider: Provider,
        account: &str,
    ) -> Result<Option<String>> {
        Ok(match self.history_account_identity(provider, account)? {
            HistoryAccountIdentity::Registered { account_id } => Some(account_id),
            HistoryAccountIdentity::Legacy { .. } | HistoryAccountIdentity::Missing => None,
        })
    }

    /// Select one existing registry account or one unambiguous legacy email.
    /// A legacy match has no registry ID and is filtered by its original email.
    fn require_history_account(&self, provider: Provider, account: &str) -> Result<Option<String>> {
        if account.trim().is_empty() {
            return Err(CautError::Config("History account cannot be blank".into()));
        }
        match self.history_account_identity(provider, account)? {
            HistoryAccountIdentity::Registered { account_id } => Ok(Some(account_id)),
            HistoryAccountIdentity::Legacy { .. } => Ok(None),
            HistoryAccountIdentity::Missing => Err(CautError::Config(format!(
                "Unknown history account '{account}' for {}",
                provider.cli_name()
            ))),
        }
    }

    pub(crate) fn history_account_identity(
        &self,
        provider: Provider,
        account: &str,
    ) -> Result<HistoryAccountIdentity> {
        let mut statement = self
            .conn
            .prepare_cached(
                "WITH candidates AS (
                 SELECT id, email, label,
                    CASE WHEN json_valid(metadata) THEN json_extract(metadata, '$.email') END AS observed_email
                 FROM accounts WHERE provider = ?1
             )
             SELECT id, CASE WHEN id = ?2 THEN 0
                    WHEN email = ?2 OR observed_email = ?2 THEN 1 ELSE 2 END AS match_priority
             FROM candidates
             WHERE id = ?2 OR email = ?2 OR observed_email = ?2 OR label = ?2
             ORDER BY match_priority
             LIMIT 2",
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare history account: {e}")))?;
        let ids = statement
            .query_map(params![provider.cli_name(), account], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| CautError::Other(anyhow::anyhow!("query history account: {e}")))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| CautError::Other(anyhow::anyhow!("read history account: {e}")))?;
        if ids.len() > 1 && ids[0].1 == ids[1].1 {
            return Err(CautError::Config(format!(
                "History account '{account}' is ambiguous for {}; select its account ID",
                provider.cli_name()
            )));
        }
        if let Some((account_id, _)) = ids.into_iter().next() {
            return Ok(HistoryAccountIdentity::Registered { account_id });
        }
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT account_org FROM (
                SELECT account_org FROM usage_snapshots
                WHERE provider = ?1 AND account_email = ?2 AND account_id IS NULL
                UNION
                SELECT account_org FROM daily_aggregates
                WHERE provider = ?1 AND account_email = ?2 AND account_id IS NULL
            ) LIMIT 2",
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare legacy account: {e}")))?;
        let organizations = statement
            .query_map(params![provider.cli_name(), account], |row| {
                row.get::<_, Option<String>>(0)
            })
            .map_err(|e| CautError::Other(anyhow::anyhow!("query legacy account: {e}")))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| CautError::Other(anyhow::anyhow!("read legacy account: {e}")))?;
        if organizations.len() > 1 {
            return Err(CautError::Config(format!(
                "Legacy history account '{account}' has multiple organizations; account-specific data is required"
            )));
        }
        Ok(organizations
            .into_iter()
            .next()
            .map_or(HistoryAccountIdentity::Missing, |organization| {
                HistoryAccountIdentity::Legacy { organization }
            }))
    }

    /// Get the latest snapshot for each provider.
    ///
    /// # Errors
    /// Returns an error if the SELECT query cannot be prepared or executed.
    pub fn get_latest_all(&self) -> Result<HashMap<Provider, StoredSnapshot>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT \
                id, provider, fetched_at, source, \
                primary_used_pct, primary_window_minutes, primary_resets_at, \
                secondary_used_pct, secondary_window_minutes, secondary_resets_at, \
                tertiary_used_pct, tertiary_window_minutes, tertiary_resets_at, \
                cost_today_usd, cost_mtd_usd, credits_remaining, \
                account_email, account_org, fetch_duration_ms, created_at \
            FROM usage_snapshots \
            ORDER BY fetched_at DESC",
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("prepare select: {e}")))?;

        let rows = stmt
            .query_map([], map_row)
            .map_err(|e| CautError::Other(anyhow::anyhow!("query latest: {e}")))?;

        let mut latest = HashMap::new();
        for row in rows {
            let snapshot = row.map_err(|e| CautError::Other(anyhow::anyhow!("map row: {e}")))?;
            latest.entry(snapshot.provider).or_insert(snapshot);
        }

        Ok(latest)
    }

    /// Get usage velocity (% change per hour) over a recent window.
    ///
    /// # Errors
    /// Returns an error if the velocity window is non-positive or the snapshot query fails.
    pub fn get_velocity(&self, provider: &Provider, window: Duration) -> Result<Option<f64>> {
        if window <= Duration::zero() {
            return Err(CautError::Config(
                "Velocity window must be greater than 0".to_string(),
            ));
        }

        let to = Utc::now();
        let from = to - window;
        let snapshots = self.get_snapshots(provider, from, to)?;

        Ok(crate::core::prediction::calculate_velocity(
            &snapshots, window,
        ))
    }

    /// Get aggregated stats for a time period.
    ///
    /// # Errors
    /// Returns an error if the snapshot query for the given period fails.
    pub fn get_stats(&self, provider: &Provider, period: &StatsPeriod) -> Result<UsageStats> {
        let (from, to) = period.to_range();
        let snapshots = self.get_snapshots(provider, from, to)?;

        let mut values = Vec::new();
        let mut total_cost = 0.0_f64;

        for snapshot in &snapshots {
            if let Some(value) = snapshot.primary_used_pct {
                values.push(value);
            }
            if let Some(cost) = snapshot.cost_today_usd {
                total_cost += cost;
            }
        }

        let sample_count = values.len();
        if sample_count == 0 {
            return Ok(UsageStats {
                average_primary_pct: 0.0,
                max_primary_pct: 0.0,
                min_primary_pct: 0.0,
                total_cost,
                sample_count: 0,
            });
        }

        let sum: f64 = values.iter().sum();
        #[allow(clippy::cast_precision_loss)] // sample count is small in practice
        let average_primary_pct = sum / sample_count as f64;
        let max_primary_pct = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min_primary_pct = values.iter().copied().fold(f64::INFINITY, f64::min);

        Ok(UsageStats {
            average_primary_pct,
            max_primary_pct,
            min_primary_pct,
            total_cost,
            sample_count,
        })
    }

    /// Cleanup old snapshots using the retention window.
    ///
    /// # Errors
    /// Returns an error if the retention days are non-positive or the cleanup query fails.
    pub fn cleanup(&self, retention_days: i64) -> Result<usize> {
        cleanup_old_snapshots(&self.conn, retention_days)
    }

    /// Apply the default unlimited retention policy.
    ///
    /// # Errors
    /// Returns an error if the cleanup query fails.
    pub fn cleanup_default(&self) -> Result<usize> {
        self.prune_default(false)
            .map(|result| result.detailed_deleted)
    }

    /// Prune the database according to the retention policy.
    ///
    /// Executes a 4-phase prune:
    /// 1. Aggregate old detailed snapshots into daily summaries
    /// 2. Delete very old aggregates
    /// 3. Check size limit and delete more if needed
    /// 4. Vacuum if significant data was removed
    ///
    /// # Errors
    /// Returns an error if the policy is invalid or any database operation
    /// during aggregation, deletion, or vacuuming fails.
    pub fn prune(&self, policy: &RetentionPolicy, dry_run: bool) -> Result<PruneResult> {
        policy.validate()?;
        let start = Instant::now();
        let mut result = PruneResult {
            dry_run,
            ..Default::default()
        };

        // Get initial size for comparison
        let initial_size = self.get_db_size()?;
        // Aggregation and deletion are atomic. A failed aggregation must never
        // leave raw observations deleted or a partially-created summary behind.
        // Run the preview inside the same transaction as a real prune. Its
        // size decisions depend on the pages freed by all earlier phases.
        let transaction = self
            .conn
            .unchecked_transaction()
            .map_err(|e| CautError::Other(anyhow::anyhow!("begin retention: {e}")))?;
        let now = Utc::now();

        // Phase 1: Expire detailed data only when an age was configured.
        if let Some(days) = policy.detailed_retention_days {
            let receipt_cutoff = now - Duration::days(days);
            // A daily summary must never include observations that remain raw:
            // retain the boundary day in full until it can be compacted atomically.
            let cutoff = if policy.compaction_enabled {
                start_of_day(receipt_cutoff.date_naive())
            } else {
                receipt_cutoff
            };
            (result.aggregates_created, result.detailed_deleted) =
                expire_snapshots(&transaction, cutoff, policy.compaction_enabled)?;
            result.session_receipts_deleted =
                super::session_history::prune_before(&self.conn, receipt_cutoff)?;
        }

        // Phase 2: Unlimited aggregate retention never expires daily summaries.
        if let Some(days) = policy.aggregate_retention_days {
            let agg_cutoff = now - Duration::days(days);
            result.aggregates_deleted = self.delete_old_aggregates(&agg_cutoff)?;
        }

        // Phase 3: Check size limit
        if let Some(max_size) = policy.max_size_bytes
            && self.get_db_size()? > max_size
        {
            result.size_limit_triggered = true;
            let (detailed_deleted, receipts_deleted, aggregates_deleted) =
                self.enforce_size_limit(&transaction, max_size)?;
            result.detailed_deleted += detailed_deleted;
            result.session_receipts_deleted += receipts_deleted;
            result.aggregates_deleted += aggregates_deleted;
        }

        if dry_run {
            transaction.rollback().map_err(|e| {
                CautError::Other(anyhow::anyhow!("roll back retention preview: {e}"))
            })?;
        } else {
            transaction
                .commit()
                .map_err(|e| CautError::Other(anyhow::anyhow!("commit retention: {e}")))?;
        }

        // Phase 4: Vacuum if significant data removed
        let significant_change = result.detailed_deleted > 100
            || result.session_receipts_deleted > 100
            || result.aggregates_deleted > 10;
        if !dry_run && (significant_change || result.size_limit_triggered) {
            self.conn
                .execute_batch("VACUUM")
                .map_err(|e| CautError::Other(anyhow::anyhow!("vacuum failed: {e}")))?;
        }

        // Calculate bytes freed
        let final_size = if dry_run {
            initial_size
        } else {
            self.get_db_size()?
        };
        result.bytes_freed = initial_size.saturating_sub(final_size);
        #[allow(clippy::cast_possible_truncation)] // prune duration in millis always fits u64
        {
            result.duration_ms = start.elapsed().as_millis() as u64;
        }

        // Record prune in history (if not dry run)
        if !dry_run {
            self.record_prune(&result)?;
        }

        Ok(result)
    }

    /// Prune with the default policy.
    ///
    /// # Errors
    /// Returns an error if any database operation during pruning fails.
    pub fn prune_default(&self, dry_run: bool) -> Result<PruneResult> {
        self.prune(&RetentionPolicy::default(), dry_run)
    }

    /// Check if pruning is needed based on the interval.
    ///
    /// # Errors
    /// Returns an error if the policy is invalid or any database operation fails.
    pub fn maybe_prune(&self, policy: &RetentionPolicy) -> Result<Option<PruneResult>> {
        policy.validate()?;
        if policy.detailed_retention_days.is_none()
            && policy.aggregate_retention_days.is_none()
            && policy.max_size_bytes.is_none()
        {
            return Ok(None);
        }

        // Check last prune time
        let should_prune = self.get_last_prune_time().is_none_or(|last| {
            let elapsed = Utc::now() - last;
            elapsed.num_hours() >= policy.prune_interval_hours
        });

        // Also check size - always prune if over limit
        let current_size = self.get_db_size()?;
        let over_size = policy
            .max_size_bytes
            .is_some_and(|limit| current_size > limit);

        if should_prune || over_size {
            Ok(Some(self.prune(policy, false)?))
        } else {
            Ok(None)
        }
    }

    /// Count rows in a specified table.
    ///
    /// # Errors
    /// Returns an error if the table name is invalid or the COUNT query fails.
    pub fn count_rows(&self, table: &str) -> Result<i64> {
        // Validate table name to prevent SQL injection
        let valid_tables = [
            "usage_snapshots",
            "daily_aggregates",
            "prune_history",
            "schema_migrations",
        ];
        if !valid_tables.contains(&table) {
            return Err(CautError::Config(format!("Invalid table name: {table}")));
        }

        let query = format!("SELECT COUNT(*) FROM {table}");
        let count: i64 = self
            .conn
            .query_row(&query, [], |row| row.get(0))
            .map_err(|e| CautError::Other(anyhow::anyhow!("count {table}: {e}")))?;

        Ok(count)
    }

    /// Get the approximate database size in bytes.
    ///
    /// # Errors
    /// Returns an error if the PRAGMA queries for page count or page size fail.
    pub fn get_db_size(&self) -> Result<u64> {
        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .map_err(|e| CautError::Other(anyhow::anyhow!("page_count: {e}")))?;

        let page_size: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(|e| CautError::Other(anyhow::anyhow!("page_size: {e}")))?;

        #[allow(clippy::cast_sign_loss)] // page count and page size are non-negative
        Ok((page_count * page_size) as u64)
    }

    /// Bytes occupied by live pages, excluding pages reusable after deletion.
    ///
    /// `SQLite` normally retains freed pages in the file until VACUUM. Using
    /// allocated size to decide whether to delete another batch would therefore
    /// discard all history even after enough space had already been reclaimed.
    fn get_live_db_size(&self) -> Result<u64> {
        let bytes: i64 = self
            .conn
            .query_row(
                "SELECT (page_count - freelist_count) * page_size
                 FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()",
                [],
                |row| row.get(0),
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("live database size: {e}")))?;
        #[allow(clippy::cast_sign_loss)] // SQLite page counts and sizes are non-negative
        Ok(bytes as u64)
    }

    /// Get the last prune timestamp.
    fn get_last_prune_time(&self) -> Option<DateTime<Utc>> {
        let result: Option<String> = self
            .conn
            .query_row(
                "SELECT pruned_at FROM prune_history WHERE dry_run = 0 ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .ok();

        result.and_then(|s| parse_optional_timestamp(Some(s)))
    }

    /// Record a prune operation in history.
    #[allow(clippy::cast_possible_wrap)] // prune counts and sizes are small enough to fit in i64
    fn record_prune(&self, result: &PruneResult) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO prune_history (\
                    pruned_at, detailed_deleted, aggregates_deleted, \
                    aggregates_created, bytes_freed, duration_ms, dry_run\
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    Utc::now().to_rfc3339(),
                    result.detailed_deleted as i64,
                    result.aggregates_deleted as i64,
                    result.aggregates_created as i64,
                    result.bytes_freed as i64,
                    result.duration_ms as i64,
                    i32::from(result.dry_run),
                ],
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("record prune: {e}")))?;
        Ok(())
    }

    /// Delete old aggregates.
    fn delete_old_aggregates(&self, cutoff: &DateTime<Utc>) -> Result<usize> {
        let cutoff_date = cutoff.format("%Y-%m-%d").to_string();
        let deleted = self
            .conn
            .execute(
                "DELETE FROM daily_aggregates WHERE date < ?1",
                [cutoff_date],
            )
            .map_err(|e| CautError::Other(anyhow::anyhow!("delete aggregates: {e}")))?;
        Ok(deleted)
    }

    /// Enforce the size cap in tier order, checking reclaimed pages after each batch.
    fn enforce_size_limit(
        &self,
        tx: &rusqlite::Transaction<'_>,
        max_bytes: u64,
    ) -> Result<(usize, usize, usize)> {
        if self.get_live_db_size()? <= max_bytes {
            return Ok((0, 0, 0));
        }
        let detailed_deleted = self.prune_oldest_snapshots(tx, max_bytes)?;
        let mut receipts_deleted = 0;
        let mut aggregates_deleted = 0;
        while self.get_live_db_size()? > max_bytes {
            let receipts = super::session_history::prune_oldest(tx, 100)?;
            receipts_deleted += receipts;
            if receipts > 0 {
                continue;
            }
            let aggregates = tx
                .execute(
                    "DELETE FROM daily_aggregates WHERE id IN (
                        SELECT id FROM daily_aggregates ORDER BY date ASC, id ASC LIMIT 100
                    )",
                    [],
                )
                .map_err(|e| CautError::Other(anyhow::anyhow!("delete aggregate batch: {e}")))?;
            aggregates_deleted += aggregates;
            if aggregates == 0 {
                break;
            }
        }
        Ok((detailed_deleted, receipts_deleted, aggregates_deleted))
    }

    fn prune_oldest_snapshots(
        &self,
        tx: &rusqlite::Transaction<'_>,
        max_bytes: u64,
    ) -> Result<usize> {
        let error = |e| CautError::Other(anyhow::anyhow!("prune snapshots by size: {e}"));
        // Parse legacy offsets and fractional seconds once. The temporary primary
        // key provides an ordered cursor without retaining all IDs in Rust memory.
        tx.execute_batch(
            "CREATE TEMP TABLE caut_snapshot_order (
                seconds INTEGER NOT NULL, nanos INTEGER NOT NULL, id INTEGER NOT NULL,
                PRIMARY KEY (seconds, nanos, id)
             ) WITHOUT ROWID",
        )
        .map_err(error)?;
        {
            let mut source = tx
                .prepare("SELECT id, fetched_at FROM usage_snapshots")
                .map_err(error)?;
            let mut rows = source.query([]).map_err(error)?;
            let mut insert = tx
                .prepare(
                    "INSERT INTO temp.caut_snapshot_order(seconds, nanos, id) VALUES (?1, ?2, ?3)",
                )
                .map_err(error)?;
            while let Some(row) = rows.next().map_err(error)? {
                let (id, at) = snapshot_time(row)?;
                insert
                    .execute(params![at.timestamp(), at.timestamp_subsec_nanos(), id])
                    .map_err(error)?;
            }
        }
        let mut total = 0;
        {
            let mut ordered = tx
                .prepare("SELECT id FROM temp.caut_snapshot_order ORDER BY seconds, nanos, id")
                .map_err(error)?;
            let mut ids = ordered
                .query_map([], |row| row.get::<_, i64>(0))
                .map_err(error)?;
            let mut delete = tx
                .prepare("DELETE FROM usage_snapshots WHERE id = ?1")
                .map_err(error)?;
            while self.get_live_db_size()? > max_bytes {
                let mut batch = 0;
                for id in ids.by_ref().take(100) {
                    batch += delete.execute([id.map_err(error)?]).map_err(error)?;
                }
                total += batch;
                if batch < 100 {
                    break;
                }
            }
        }
        tx.execute_batch("DROP TABLE temp.caut_snapshot_order")
            .map_err(error)?;
        Ok(total)
    }
}

pub(crate) struct DailyUsage {
    pub date: NaiveDate,
    pub average: Option<f64>,
    pub maximum: Option<f64>,
    pub cost: Option<f64>,
}

/// Stored snapshot record.
#[derive(Debug, Clone)]
pub struct StoredSnapshot {
    pub id: i64,
    pub provider: Provider,
    pub fetched_at: DateTime<Utc>,
    pub source: String,

    pub primary_used_pct: Option<f64>,
    pub primary_window_minutes: Option<i32>,
    pub primary_resets_at: Option<DateTime<Utc>>,

    pub secondary_used_pct: Option<f64>,
    pub secondary_window_minutes: Option<i32>,
    pub secondary_resets_at: Option<DateTime<Utc>>,

    pub tertiary_used_pct: Option<f64>,
    pub tertiary_window_minutes: Option<i32>,
    pub tertiary_resets_at: Option<DateTime<Utc>>,

    pub cost_today_usd: Option<f64>,
    pub cost_mtd_usd: Option<f64>,
    pub credits_remaining: Option<f64>,

    pub account_email: Option<String>,
    pub account_org: Option<String>,

    pub fetch_duration_ms: Option<i64>,
    pub created_at: Option<DateTime<Utc>>,
}

/// Aggregated usage statistics.
pub struct UsageStats {
    pub average_primary_pct: f64,
    pub max_primary_pct: f64,
    pub min_primary_pct: f64,
    pub total_cost: f64,
    pub sample_count: usize,
}

/// Statistics time period selector.
#[derive(Debug, Clone)]
pub enum StatsPeriod {
    Today,
    Yesterday,
    Last7Days,
    Last30Days,
    ThisMonth,
    LastMonth,
    Custom {
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    },
}

impl StatsPeriod {
    fn to_range(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        match self {
            Self::Today => {
                let now = Utc::now();
                let start = start_of_day(now.date_naive());
                (start, now)
            }
            Self::Yesterday => {
                let now = Utc::now();
                let today = now.date_naive();
                let start = start_of_day(today - Duration::days(1));
                let end = start_of_day(today);
                (start, end)
            }
            Self::Last7Days => {
                let now = Utc::now();
                (now - Duration::days(7), now)
            }
            Self::Last30Days => {
                let now = Utc::now();
                (now - Duration::days(30), now)
            }
            Self::ThisMonth => {
                let now = Utc::now();
                let today = now.date_naive();
                let start = start_of_month(today);
                (start, now)
            }
            Self::LastMonth => {
                let now = Utc::now();
                let today = now.date_naive();
                let this_month = start_of_month(today);
                let last_month = start_of_previous_month(today);
                (last_month, this_month)
            }
            Self::Custom { from, to } => (*from, *to),
        }
    }
}

/// The stable, non-secret identity shared by persistence and live forecasts.
/// Display labels can change independently of provider logins and token IDs.
pub(crate) fn observed_account_key(
    payload: &ProviderPayload,
    token_account_id: Option<&str>,
) -> Option<String> {
    let identity = payload.usage.identity.as_ref();
    let email = identity
        .and_then(|i| i.account_email.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let organization = identity
        .and_then(|i| i.account_organization.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let label = payload
        .account
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let token_account_id = token_account_id.filter(|value| !value.trim().is_empty());
    Some(if let Some(id) = token_account_id {
        format!("token:{id}")
    } else if let Some(email) = email {
        // JSON encoding avoids delimiter collisions and distinguishes the
        // same email used for two organizations with independent quotas.
        format!("identity:{}", serde_json::json!([email, organization]))
    } else if let Some(label) = label {
        format!("label:{label}")
    } else {
        format!("scope:{}", payload.anonymous_observation_scope()?)
    })
}

/// Resolve an observation into a stable, non-secret registry identity.
fn observed_account(
    provider: Provider,
    payload: &ProviderPayload,
    token_account_id: Option<&str>,
) -> Option<Account> {
    let key = observed_account_key(payload, token_account_id)?;
    let identity = payload.usage.identity.as_ref();
    let email = identity
        .and_then(|i| i.account_email.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let organization = identity
        .and_then(|i| i.account_organization.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let label = payload
        .account
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let token_account_id = token_account_id.filter(|value| !value.trim().is_empty());
    let mut account = Account::new(provider.cli_name(), &key);
    account.label = label.or(email).map(String::from);
    account.last_seen_at = Some(payload.usage.updated_at);
    account.metadata = Some(
        serde_json::json!({
            "email": email,
            "organization": organization,
            "tokenAccountId": token_account_id,
        })
        .to_string(),
    );
    Some(account)
}

/// Select by exact instant once, then archive and delete those same IDs in the
/// caller's transaction. Raw timestamp text may carry offsets and fractional
/// seconds that `SQLite`'s date functions would round into the next UTC day.
pub(super) fn expire_snapshots(
    tx: &rusqlite::Transaction<'_>,
    cutoff: DateTime<Utc>,
    compact: bool,
) -> Result<(usize, usize)> {
    let error = |e| CautError::Other(anyhow::anyhow!("prune usage snapshots: {e}"));
    tx.execute_batch(
        "CREATE TEMP TABLE caut_expired_snapshots (
            id INTEGER PRIMARY KEY, utc_day TEXT, utc_at TEXT
         )",
    )
    .map_err(error)?;
    {
        // RFC 3339 uses a four-digit local year and offsets of less than a
        // day. This broad index bound only discards definitely newer dates.
        let bound = cutoff
            .date_naive()
            .checked_add_days(chrono::Days::new(2))
            .filter(|day| (0..=9999).contains(&day.year()))
            .map(|day| day.to_string());
        let sql = if bound.is_some() {
            "SELECT id, fetched_at FROM usage_snapshots WHERE fetched_at < ?1"
        } else {
            "SELECT id, fetched_at FROM usage_snapshots"
        };
        let mut source = tx.prepare(sql).map_err(error)?;
        let mut rows = source
            .query(rusqlite::params_from_iter(bound))
            .map_err(error)?;
        let mut insert = tx
            .prepare(
                "INSERT INTO temp.caut_expired_snapshots(id, utc_day, utc_at) VALUES (?1, ?2, ?3)",
            )
            .map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let (id, at) = snapshot_time(row)?;
            if at < cutoff {
                insert
                    .execute(params![
                        id,
                        compact.then(|| at.date_naive().to_string()),
                        compact.then(|| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)),
                    ])
                    .map_err(error)?;
            }
        }
    }
    // Fixed-width UTC timestamps sort chronologically within each UTC day.
    // Append late samples to avoid replacing an earlier batch for the same day.
    let summaries = if compact {
        tx.execute(
            "INSERT INTO daily_aggregates (
                provider, date, account_id, account_email, account_org,
                primary_avg_used_pct, primary_max_used_pct, primary_min_used_pct, primary_samples,
                secondary_avg_used_pct, secondary_max_used_pct, secondary_min_used_pct, secondary_samples,
                tertiary_avg_used_pct, tertiary_max_used_pct, tertiary_min_used_pct, tertiary_samples,
                total_cost_usd, sample_count, first_fetch, last_fetch
             ) SELECT provider, expired.utc_day, account_id, account_email, account_org,
                AVG(primary_used_pct), MAX(primary_used_pct), MIN(primary_used_pct), COUNT(primary_used_pct),
                AVG(secondary_used_pct), MAX(secondary_used_pct), MIN(secondary_used_pct), COUNT(secondary_used_pct),
                AVG(tertiary_used_pct), MAX(tertiary_used_pct), MIN(tertiary_used_pct), COUNT(tertiary_used_pct),
                MAX(cost_today_usd), COUNT(*), MIN(expired.utc_at), MAX(expired.utc_at)
             FROM temp.caut_expired_snapshots AS expired
             JOIN usage_snapshots AS s ON s.id = expired.id
             GROUP BY provider, expired.utc_day, account_id, account_email, account_org",
            [],
        )
        .map_err(error)?
    } else {
        0
    };
    let deleted = tx
        .execute(
            "DELETE FROM usage_snapshots WHERE id IN (SELECT id FROM temp.caut_expired_snapshots)",
            [],
        )
        .map_err(error)?;
    tx.execute_batch("DROP TABLE temp.caut_expired_snapshots")
        .map_err(error)?;
    Ok((summaries, deleted))
}

fn snapshot_time(row: &Row<'_>) -> Result<(i64, DateTime<Utc>)> {
    let error = |e| CautError::Other(anyhow::anyhow!("read usage snapshot timestamp: {e}"));
    let id: i64 = row.get(0).map_err(error)?;
    let at = parse_timestamp(&row.get::<_, String>(1).map_err(error)?).map_err(|_| {
        CautError::Other(anyhow::anyhow!(
            "invalid fetched_at for usage snapshot {id}"
        ))
    })?;
    Ok((id, at))
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<StoredSnapshot> {
    let provider_name: String = row.get(1)?;
    let provider = Provider::from_cli_name(&provider_name).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(StoredSnapshot {
        id: row.get(0)?,
        provider,
        fetched_at: parse_timestamp(&row.get::<_, String>(2)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        source: row.get(3)?,

        primary_used_pct: row.get(4)?,
        primary_window_minutes: row.get(5)?,
        primary_resets_at: parse_optional_timestamp(row.get(6)?),

        secondary_used_pct: row.get(7)?,
        secondary_window_minutes: row.get(8)?,
        secondary_resets_at: parse_optional_timestamp(row.get(9)?),

        tertiary_used_pct: row.get(10)?,
        tertiary_window_minutes: row.get(11)?,
        tertiary_resets_at: parse_optional_timestamp(row.get(12)?),

        cost_today_usd: row.get(13)?,
        cost_mtd_usd: row.get(14)?,
        credits_remaining: row.get(15)?,

        account_email: row.get(16)?,
        account_org: row.get(17)?,

        fetch_duration_ms: row.get(18)?,
        created_at: parse_optional_timestamp(row.get(19)?),
    })
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CautError::Other(anyhow::anyhow!("invalid timestamp '{value}': {e}")))
}

fn parse_optional_timestamp(value: Option<String>) -> Option<DateTime<Utc>> {
    value.and_then(|v| {
        DateTime::parse_from_rfc3339(&v)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    })
}

fn start_of_day(date: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight"))
}

fn start_of_month(date: NaiveDate) -> DateTime<Utc> {
    let start = NaiveDate::from_ymd_opt(date.year(), date.month(), 1).expect("start of month");
    start_of_day(start)
}

fn start_of_previous_month(date: NaiveDate) -> DateTime<Utc> {
    let (year, month) = if date.month() == 1 {
        (date.year() - 1, 12)
    } else {
        (date.year(), date.month() - 1)
    };

    let start = NaiveDate::from_ymd_opt(year, month, 1).expect("start of previous month");
    start_of_day(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{ProviderIdentity, RateWindow, UsageSnapshot};

    fn open_temp_store() -> HistoryStore {
        HistoryStore::open_in_memory().expect("open store")
    }

    fn make_snapshot(at: DateTime<Utc>, used: f64) -> UsageSnapshot {
        UsageSnapshot {
            ordinary_usage_allowed: None,
            primary: Some(RateWindow {
                used_percent: used,
                window_minutes: Some(180),
                resets_at: Some(at + Duration::minutes(30)),
                reset_description: None,
            }),
            secondary: None,
            tertiary: None,
            scoped: Vec::new(),
            balances: Vec::new(),
            provider_cost: None,
            updated_at: at,
            identity: Some(ProviderIdentity {
                account_email: Some("user@example.com".to_string()),
                account_organization: Some("org".to_string()),
                login_method: Some("test".to_string()),
            }),
        }
    }

    #[test]
    fn native_switch_audit_requires_two_confirmed_native_identities() {
        use crate::storage::switches::SwitchFilter;
        use crate::test_utils::make_test_provider_payload_minimal;

        let store = open_temp_store();
        let now = Utc::now();
        let filter = SwitchFilter {
            provider: Some(Provider::Codex),
            since: now - Duration::hours(1),
            until: now + Duration::hours(1),
            limit: 100,
        };
        let mut first = make_test_provider_payload_minimal("codex", "oauth");
        first.account = Some("personal".into());
        first.usage = make_snapshot(now - Duration::minutes(5), 20.0);
        store
            .record_fetch(&first, SnapshotTrigger::Switch, None, None)
            .unwrap();
        assert!(store.switch_history().list(&filter).unwrap().is_empty());

        let mut second = first.clone();
        second.account = Some("team".into());
        second.usage.updated_at = now - Duration::minutes(4);
        second.usage.identity.as_mut().unwrap().account_email = Some("team@example.com".into());
        store
            .record_fetch(&second, SnapshotTrigger::Switch, None, None)
            .unwrap();
        let events = store.switch_history().list(&filter).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].scope, "native_login");
        assert_eq!(events[0].trigger, "observed");
        assert_eq!(events[0].status, "succeeded");
        assert_eq!(
            events[0].from_account.as_ref().unwrap().label.as_deref(),
            Some("personal")
        );
        assert_eq!(
            events[0].to_account.as_ref().unwrap().label.as_deref(),
            Some("team")
        );
        assert_ne!(
            events[0].from_account.as_ref().unwrap().id,
            events[0].to_account.as_ref().unwrap().id
        );

        let mut saved = first.clone();
        saved.usage.updated_at = now - Duration::minutes(3);
        store
            .record_fetch(
                &saved,
                SnapshotTrigger::Switch,
                Some("saved-token-id"),
                None,
            )
            .unwrap();
        let mut anonymous = first;
        anonymous.account = None;
        anonymous.usage.identity = None;
        anonymous.usage.updated_at = now - Duration::minutes(2);
        store
            .record_fetch(&anonymous, SnapshotTrigger::Switch, None, None)
            .unwrap();
        second.usage.updated_at = now - Duration::minutes(1);
        store
            .record_fetch(&second, SnapshotTrigger::Switch, None, None)
            .unwrap();
        assert_eq!(store.switch_history().list(&filter).unwrap().len(), 1);
    }

    #[test]
    fn native_switch_audit_rolls_back_with_its_failed_usage_observation() {
        use crate::storage::switches::SwitchFilter;
        use crate::test_utils::make_test_provider_payload_minimal;

        let store = open_temp_store();
        let now = Utc::now();
        let filter = SwitchFilter {
            provider: None,
            since: now - Duration::hours(1),
            until: now + Duration::hours(1),
            limit: 100,
        };
        let mut payload = make_test_provider_payload_minimal("codex", "oauth");
        payload.usage = make_snapshot(now - Duration::minutes(2), 20.0);
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, None, None)
            .unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_snapshot BEFORE INSERT ON usage_snapshots
             BEGIN SELECT RAISE(ABORT, 'simulated snapshot failure'); END;",
            )
            .unwrap();
        payload.usage.updated_at = now - Duration::minutes(1);
        payload.usage.identity.as_mut().unwrap().account_email = Some("other@example.com".into());
        assert!(
            store
                .record_fetch(&payload, SnapshotTrigger::Switch, None, None)
                .is_err()
        );
        assert!(store.switch_history().list(&filter).unwrap().is_empty());
        let account_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(account_count, 1);

        store
            .conn
            .execute_batch("DROP TRIGGER reject_snapshot")
            .unwrap();
        store
            .record_fetch(&payload, SnapshotTrigger::Switch, None, None)
            .unwrap();
        assert_eq!(store.switch_history().list(&filter).unwrap().len(), 1);
    }

    #[test]
    fn record_and_query_snapshot() {
        let store = open_temp_store();
        let now = Utc::now();
        let snapshot = make_snapshot(now, 42.0);

        let id = store
            .record_snapshot(&snapshot, &Provider::Codex)
            .expect("record snapshot");
        assert!(id > 0);

        let results = store
            .get_snapshots(
                &Provider::Codex,
                now - Duration::hours(1),
                now + Duration::hours(1),
            )
            .expect("query snapshots");

        assert_eq!(results.len(), 1);
        let stored = &results[0];
        assert_eq!(stored.provider, Provider::Codex);
        assert_eq!(stored.primary_used_pct, Some(42.0));
        assert_eq!(stored.source, "unknown");
    }

    #[test]
    fn renamed_local_accounts_keep_their_forecast_history() {
        use crate::core::prediction::{ForecastMethod, forecast_from_store};
        use crate::test_utils::make_test_provider_payload_minimal;

        let store = open_temp_store();
        let now = Utc::now();
        let mut payload = make_test_provider_payload_minimal("codex", "oauth");
        payload.account = Some("user@example.com".to_string());
        payload.usage = make_snapshot(now - Duration::hours(1), 10.0);
        payload.usage.primary.as_mut().unwrap().resets_at = Some(now + Duration::hours(2));
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, None, None)
            .unwrap();
        let key = observed_account_key(&payload, None).unwrap();
        let db = MultiAccountDb::new(&store.conn);
        let account = db.find_account("codex", &key).unwrap().unwrap();
        db.update_label(&account.id, Some("Personal laptop"))
            .unwrap();

        payload.usage.updated_at = now;
        payload.usage.primary.as_mut().unwrap().used_percent = 30.0;
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, None, None)
            .unwrap();
        assert_eq!(
            db.get_account(&account.id)
                .unwrap()
                .unwrap()
                .label
                .as_deref(),
            Some("Personal laptop")
        );
        assert_eq!(
            observed_account_key(&payload, None).as_deref(),
            Some(key.as_str())
        );
        let forecasts = forecast_from_store(&payload, Some(&store), Some(&key), now).unwrap();
        assert!(forecasts.history_error.is_none());
        let primary = forecasts.primary_forecast.unwrap();
        assert_eq!(primary.method, Some(ForecastMethod::RecentHistory));
        assert!((primary.velocity_percent_per_hour.unwrap() - 20.0).abs() < 0.001);

        payload
            .usage
            .identity
            .as_mut()
            .unwrap()
            .account_organization = Some("different organization".to_string());
        let other_key = observed_account_key(&payload, None).unwrap();
        assert_ne!(other_key, key);
        assert!(
            store
                .get_snapshots_for_account(
                    &Provider::Codex,
                    Some(&other_key),
                    now - Duration::hours(6),
                    now,
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn verified_ambient_scopes_isolate_history_without_exporting_identity() {
        use crate::core::models::{ProviderIdentity, ProviderPayload};
        use crate::core::prediction::{ForecastMethod, forecast_from_store};
        use crate::test_utils::make_test_provider_payload_minimal;

        let store = open_temp_store();
        let now = Utc::now();
        let mut payload = make_test_provider_payload_minimal("factory", "api");
        payload.usage = make_snapshot(now - Duration::hours(1), 10.0);
        payload.usage.identity = None;
        payload.usage.primary.as_mut().unwrap().resets_at = Some(now + Duration::hours(2));
        payload.observation_scope = Some("factory-scope-a".into());
        let key_a = observed_account_key(&payload, None).unwrap();
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, None, None)
            .unwrap();

        let mut other = payload.clone();
        other.observation_scope = Some("factory-scope-b".into());
        other.usage.updated_at = now - Duration::minutes(30);
        other.usage.primary.as_mut().unwrap().used_percent = 90.0;
        let key_b = observed_account_key(&other, None).unwrap();
        assert_ne!(key_a, key_b);
        store
            .record_fetch(&other, SnapshotTrigger::Manual, None, None)
            .unwrap();

        payload.usage.updated_at = now;
        payload.usage.primary.as_mut().unwrap().used_percent = 30.0;
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, None, None)
            .unwrap();
        for (key, count) in [(&key_a, 2), (&key_b, 1)] {
            let snapshots = store
                .get_snapshots_for_account(
                    &Provider::Factory,
                    Some(key),
                    now - Duration::hours(6),
                    now,
                )
                .unwrap();
            assert_eq!(snapshots.len(), count);
            assert!(snapshots.iter().all(|snapshot| {
                snapshot.account_email.is_none() && snapshot.account_org.is_none()
            }));
        }
        let forecasts = forecast_from_store(&payload, Some(&store), Some(&key_a), now).unwrap();
        let primary = forecasts.primary_forecast.unwrap();
        assert_eq!(primary.method, Some(ForecastMethod::RecentHistory));
        assert!((primary.velocity_percent_per_hour.unwrap() - 20.0).abs() < 0.001);

        let mut public = serde_json::to_value(&payload).unwrap();
        assert!(!public.to_string().contains("factory-scope-a"));
        public["observationScope"] = serde_json::json!("untrusted-scope");
        let decoded: ProviderPayload = serde_json::from_value(public).unwrap();
        assert!(decoded.observation_scope.is_none());
        assert!(observed_account_key(&decoded, None).is_none());

        // Stable known identities retain precedence over changing credentials.
        assert_eq!(
            observed_account_key(&payload, Some("saved-account")).as_deref(),
            Some("token:saved-account")
        );
        payload.account = Some("work".into());
        assert_eq!(
            observed_account_key(&payload, None).as_deref(),
            Some("label:work")
        );
        payload.usage.identity = Some(ProviderIdentity {
            account_email: Some("person@example.com".into()),
            ..ProviderIdentity::default()
        });
        let known = observed_account_key(&payload, None).unwrap();
        payload.observation_scope = Some("rotated-credential-scope".into());
        assert_eq!(
            observed_account_key(&payload, None).as_deref(),
            Some(known.as_str())
        );
        assert!(known.starts_with("identity:"));
    }

    #[test]
    fn exact_account_ids_and_stable_keys_take_precedence_over_labels() {
        use crate::test_utils::make_test_provider_payload_minimal;

        let store = open_temp_store();
        let now = Utc::now();
        let mut payload = make_test_provider_payload_minimal("codex", "oauth");
        payload.account = Some("shared".to_string());
        payload.usage = make_snapshot(now, 25.0);
        let expected = store
            .record_fetch(&payload, SnapshotTrigger::Manual, Some("personal"), None)
            .unwrap();
        let db = MultiAccountDb::new(&store.conn);
        let account = db.find_account("codex", "token:personal").unwrap().unwrap();
        db.insert_account(&Account::new("codex", "token:other-key").with_label("token:personal"))
            .unwrap();
        db.insert_account(&Account::new("codex", "token:other-id").with_label(&account.id))
            .unwrap();

        for selector in ["token:personal", account.id.as_str()] {
            let snapshots = store
                .get_snapshots_for_account(
                    &Provider::Codex,
                    Some(selector),
                    now - Duration::hours(1),
                    now,
                )
                .unwrap();
            assert_eq!(snapshots.len(), 1);
            assert_eq!(snapshots[0].id, expected);
            assert_eq!(snapshots[0].primary_used_pct, Some(25.0));
        }

        db.insert_account(&Account::new("codex", "token:shared-label").with_label("shared"))
            .unwrap();
        let error = store
            .get_snapshots_for_account(
                &Provider::Codex,
                Some("shared"),
                now - Duration::hours(1),
                now,
            )
            .unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
    }

    #[test]
    fn latest_snapshot_per_provider() {
        let store = open_temp_store();
        let now = Utc::now();

        store
            .record_snapshot(
                &make_snapshot(now - Duration::minutes(10), 10.0),
                &Provider::Codex,
            )
            .expect("record codex");
        store
            .record_snapshot(&make_snapshot(now, 20.0), &Provider::Codex)
            .expect("record codex latest");
        store
            .record_snapshot(&make_snapshot(now, 30.0), &Provider::Claude)
            .expect("record claude");

        let latest = store.get_latest_all().expect("latest all");
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[&Provider::Codex].primary_used_pct, Some(20.0));
        assert_eq!(latest[&Provider::Claude].primary_used_pct, Some(30.0));
    }

    #[test]
    fn velocity_computation() {
        let store = open_temp_store();
        let now = Utc::now();
        let resets_at = now + Duration::minutes(30);

        // Both observations belong to the same quota window. The generic
        // fixture otherwise advances the reset with each observation.
        for (at, used) in [(now - Duration::hours(2), 10.0), (now, 30.0)] {
            let mut snapshot = make_snapshot(at, used);
            snapshot.primary.as_mut().expect("primary window").resets_at = Some(resets_at);
            store
                .record_snapshot(&snapshot, &Provider::Codex)
                .expect("record snapshot");
        }

        let velocity = store
            .get_velocity(&Provider::Codex, Duration::hours(3))
            .expect("velocity")
            .expect("some velocity");

        // 20 percentage points over 2 hours = 10 pct/hour
        assert!((velocity - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn stats_period_ranges() {
        let store = open_temp_store();
        let now = Utc::now();

        store
            .record_snapshot(
                &make_snapshot(now - Duration::hours(1), 10.0),
                &Provider::Codex,
            )
            .expect("record 1");
        store
            .record_snapshot(
                &make_snapshot(now - Duration::minutes(10), 30.0),
                &Provider::Codex,
            )
            .expect("record 2");

        let stats = store
            .get_stats(&Provider::Codex, &StatsPeriod::Last7Days)
            .expect("stats");
        assert_eq!(stats.sample_count, 2);
        assert!((stats.average_primary_pct - 20.0).abs() < f64::EPSILON);
    }

    #[test]
    fn cleanup_defaults_to_retention() {
        let store = open_temp_store();
        let deleted = store.cleanup_default().expect("cleanup");
        assert_eq!(deleted, 0);
    }

    #[test]
    fn default_retention_preserves_old_detail_and_aggregates() {
        let store = open_temp_store();
        let old = Utc::now() - Duration::days(2_000);
        store
            .record_snapshot(&make_snapshot(old, 50.0), &Provider::Codex)
            .expect("record old history");
        store
            .conn
            .execute(
                "INSERT INTO daily_aggregates (provider, date, sample_count)
                 VALUES ('claude', ?1, 10)",
                [old.date_naive().to_string()],
            )
            .expect("record old aggregate");

        assert!(
            store
                .maybe_prune(&RetentionPolicy::default())
                .expect("automatic prune")
                .is_none()
        );
        let result = store.prune_default(false).expect("manual default prune");
        assert_eq!(result.detailed_deleted, 0);
        assert_eq!(result.aggregates_deleted, 0);
        assert_eq!(result.aggregates_created, 0);
        assert_eq!(store.cleanup_default().expect("default cleanup"), 0);
        assert_eq!(store.count_rows("usage_snapshots").expect("snapshots"), 1);
        assert_eq!(store.count_rows("daily_aggregates").expect("aggregates"), 1);
    }

    #[test]
    fn configured_expiration_does_not_enable_compaction() {
        let store = open_temp_store();
        let now = Utc::now();
        for age in [1, 60] {
            let at = now - Duration::days(age);
            store
                .record_snapshot(&make_snapshot(at, 50.0), &Provider::Codex)
                .expect("record history");
            store
                .conn
                .execute(
                    "INSERT INTO daily_aggregates (provider, date, sample_count)
                     VALUES ('claude', ?1, 10)",
                    [at.date_naive().to_string()],
                )
                .expect("record aggregate");
        }
        let config: crate::storage::config::Config =
            toml::from_str("[storage]\nretention = 30").expect("retention config");
        let policy = config.storage.retention_policy().expect("retention policy");
        let result = store.prune(&policy, false).expect("expire old history");

        assert_eq!(result.detailed_deleted, 1);
        assert_eq!(result.aggregates_deleted, 1);
        assert_eq!(result.aggregates_created, 0);
        assert_eq!(store.count_rows("usage_snapshots").expect("snapshots"), 1);
        assert_eq!(store.count_rows("daily_aggregates").expect("aggregates"), 1);
    }

    #[test]
    fn compaction_can_keep_daily_summaries_indefinitely() {
        let store = open_temp_store();
        store
            .record_snapshot(
                &make_snapshot(Utc::now() - Duration::days(800), 50.0),
                &Provider::Codex,
            )
            .expect("record old history");

        let policy = RetentionPolicy::default().with_detailed_days(90);
        let result = store.prune(&policy, false).expect("compact old history");

        assert_eq!(result.detailed_deleted, 1);
        assert_eq!(result.aggregates_created, 1);
        assert_eq!(result.aggregates_deleted, 0);
        assert_eq!(store.count_rows("daily_aggregates").expect("aggregates"), 1);
    }

    #[test]
    fn compaction_and_deletion_roll_back_together() {
        let store = open_temp_store();
        store
            .record_snapshot(
                &make_snapshot(Utc::now() - Duration::days(10), 50.0),
                &Provider::Codex,
            )
            .expect("record old history");
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_deletion BEFORE DELETE ON usage_snapshots
                 BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;",
            )
            .expect("install failure trigger");

        let policy = RetentionPolicy::default().with_detailed_days(5);
        assert!(store.prune(&policy, false).is_err());
        assert_eq!(store.count_rows("usage_snapshots").expect("snapshots"), 1);
        assert_eq!(store.count_rows("daily_aggregates").expect("aggregates"), 0);
        assert_eq!(store.count_rows("prune_history").expect("prune audit"), 0);
    }

    #[test]
    fn compaction_retains_the_whole_boundary_day() {
        let store = open_temp_store();
        let boundary_day = start_of_day((Utc::now() - Duration::days(5)).date_naive());
        for at in [
            boundary_day - Duration::hours(1),
            boundary_day + Duration::hours(1),
            boundary_day + Duration::hours(23),
        ] {
            store
                .record_snapshot(&make_snapshot(at, 50.0), &Provider::Codex)
                .expect("record boundary history");
        }

        let policy = RetentionPolicy::default().with_detailed_days(5);
        let result = store.prune(&policy, false).expect("compact complete days");

        assert_eq!(result.detailed_deleted, 1);
        assert_eq!(result.aggregates_created, 1);
        let remaining = store
            .get_snapshots(
                &Provider::Codex,
                boundary_day,
                boundary_day + Duration::days(1),
            )
            .expect("boundary observations");
        assert_eq!(remaining.len(), 2);
        let summarized: i64 = store
            .conn
            .query_row(
                "SELECT SUM(sample_count) FROM daily_aggregates",
                [],
                |row| row.get(0),
            )
            .expect("summarized observations");
        assert_eq!(summarized, 1);
    }

    #[test]
    fn retention_compacts_the_utc_day_and_keeps_the_exact_cutoff() {
        let store = open_temp_store();
        let cutoff = start_of_day((Utc::now() - Duration::days(5)).date_naive());
        let day = cutoff.date_naive();
        let previous = (cutoff - Duration::days(1)).date_naive();
        // The older instant sorts later as text. SQLite's timestamp parser also
        // rounds the last nanosecond up to midnight.
        let first = format!("{day}T02:00:00+05:00");
        let last = format!("{previous}T21:59:59.999999999-02:00");
        let equal = format!("{previous}T19:00:00-05:00");
        let newer = format!("{previous}T19:00:00.000000001-05:00");
        for raw in [&first, &last, &equal, &newer] {
            store.conn.execute(
                "INSERT INTO usage_snapshots(provider, source, fetched_at) VALUES ('codex','test',?1)",
                [raw],
            ).unwrap();
        }
        let policy = RetentionPolicy::default().with_detailed_days(5);
        for dry_run in [true, false] {
            let result = store.prune(&policy, dry_run).unwrap();
            assert_eq!((result.aggregates_created, result.detailed_deleted), (1, 2));
            assert_eq!(
                store.count_rows("usage_snapshots").unwrap(),
                if dry_run { 4 } else { 2 }
            );
        }
        let summary: (String, i64, String, String) = store
            .conn
            .query_row(
                "SELECT date, sample_count, first_fetch, last_fetch FROM daily_aggregates",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            summary,
            (
                previous.to_string(),
                2,
                format!("{previous}T21:00:00.000000000Z"),
                format!("{previous}T23:59:59.999999999Z"),
            )
        );
        let kept = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM usage_snapshots WHERE fetched_at IN (?1,?2)",
                params![equal, newer],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(kept, 2);
    }

    #[test]
    fn expiration_preserves_nanoseconds_and_rolls_back_on_invalid_candidate() {
        let store = open_temp_store();
        let cutoff = parse_timestamp("2026-03-07T23:59:00.000000001Z").unwrap();
        for raw in [
            "2026-03-08T23:58:00+23:59",
            "2026-03-07T18:59:00.000000001-05:00",
            "2026-03-07T23:59:00.000000002Z",
            "0000-invalid",
        ] {
            store.conn.execute(
                "INSERT INTO usage_snapshots(provider, source, fetched_at) VALUES ('codex','test',?1)",
                [raw],
            ).unwrap();
        }
        let tx = store.conn.unchecked_transaction().unwrap();
        assert!(expire_snapshots(&tx, cutoff, false).is_err());
        tx.rollback().unwrap();
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 4);
        store
            .conn
            .execute(
                "DELETE FROM usage_snapshots WHERE fetched_at = '0000-invalid'",
                [],
            )
            .unwrap();
        let tx = store.conn.unchecked_transaction().unwrap();
        assert_eq!(expire_snapshots(&tx, cutoff, false).unwrap(), (0, 1));
        tx.commit().unwrap();
        let retained = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM usage_snapshots WHERE fetched_at IN (
                '2026-03-07T18:59:00.000000001-05:00','2026-03-07T23:59:00.000000002Z')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(retained, 2);
    }

    #[test]
    fn compaction_preserves_separate_accounts_on_the_same_day() {
        for different_organization in [false, true] {
            let store = open_temp_store();
            let old = start_of_day((Utc::now() - Duration::days(10)).date_naive());
            store
                .record_snapshot(&make_snapshot(old, 20.0), &Provider::Codex)
                .expect("first account");
            let mut other = make_snapshot(old + Duration::hours(1), 80.0);
            let identity = other.identity.as_mut().expect("account identity");
            if different_organization {
                identity.account_organization = Some("other-organization".to_string());
            } else {
                identity.account_email = Some("other@example.com".to_string());
            }
            store
                .record_snapshot(&other, &Provider::Codex)
                .expect("second account");
            let policy = RetentionPolicy::default().with_detailed_days(5);

            let preview = store.prune(&policy, true).expect("preview");
            assert_eq!(
                (preview.aggregates_created, preview.detailed_deleted),
                (2, 2)
            );
            let result = store.prune(&policy, false).expect("compact");
            assert_eq!((result.aggregates_created, result.detailed_deleted), (2, 2));
            let mut stmt = store
                .conn
                .prepare(
                    "SELECT account_email, account_org, primary_avg_used_pct, primary_samples
                 FROM daily_aggregates ORDER BY primary_avg_used_pct",
                )
                .expect("query summaries");
            let rows: Vec<(String, Option<String>, f64, i64)> = stmt
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_ne!((&rows[0].0, &rows[0].1), (&rows[1].0, &rows[1].1));
            assert_eq!((rows[0].2, rows[0].3), (20.0, 1));
            assert_eq!((rows[1].2, rows[1].3), (80.0, 1));
        }
    }

    #[test]
    fn compaction_preserves_late_samples_overlapping_existing_summaries() {
        let store = open_temp_store();
        let old = start_of_day((Utc::now() - Duration::days(10)).date_naive());
        store
            .record_snapshot(&make_snapshot(old, 20.0), &Provider::Codex)
            .expect("original observation");
        let policy = RetentionPolicy::default().with_detailed_days(5);
        store.prune(&policy, false).expect("initial compaction");
        store
            .record_snapshot(
                &make_snapshot(old + Duration::hours(1), 80.0),
                &Provider::Codex,
            )
            .expect("late observation");

        let result = store
            .prune(&policy, false)
            .expect("compact late observations");
        assert_eq!((result.aggregates_created, result.detailed_deleted), (1, 1));
        let retry = store.prune(&policy, false).expect("retry");
        assert_eq!((retry.aggregates_created, retry.detailed_deleted), (0, 0));
        let (count, weighted): (i64, f64) = store
            .conn
            .query_row(
                "SELECT SUM(primary_samples), SUM(primary_avg_used_pct * primary_samples)
             FROM daily_aggregates",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("unaltered original and late sample");
        assert_eq!(count, 2);
        assert!((weighted - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn prune_aggregates_old_snapshots() {
        let store = open_temp_store();
        let now = Utc::now();
        let old_date = now - Duration::days(10);

        // Insert old snapshot (10 days old)
        store
            .record_snapshot(&make_snapshot(old_date, 50.0), &Provider::Codex)
            .expect("record old");

        // Insert new snapshot (1 day old)
        store
            .record_snapshot(
                &make_snapshot(now - Duration::days(1), 60.0),
                &Provider::Codex,
            )
            .expect("record new");

        // Policy: keep detailed for 5 days
        let policy = RetentionPolicy::default().with_detailed_days(5);

        let result = store.prune(&policy, false).expect("prune");

        assert_eq!(result.detailed_deleted, 1);
        assert_eq!(result.aggregates_created, 1);

        // Verify detailed counts
        let detailed_count = store
            .count_rows("usage_snapshots")
            .expect("count snapshots");
        assert_eq!(detailed_count, 1); // Only the new one remains

        // Verify aggregate counts
        let agg_count = store
            .count_rows("daily_aggregates")
            .expect("count aggregates");
        assert_eq!(agg_count, 1);

        // Verify aggregate data directly.
        let agg_row: f64 = store
            .conn
            .query_row(
                "SELECT primary_avg_used_pct FROM daily_aggregates",
                [],
                |row| row.get(0),
            )
            .expect("query aggregate");

        assert!((agg_row - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn size_limit_stops_after_reclaiming_enough_pages() {
        let store = open_temp_store();
        let now = Utc::now();
        for minute in 0..300 {
            store
                .record_snapshot(
                    &make_snapshot(now - Duration::minutes(minute), 50.0),
                    &Provider::Codex,
                )
                .expect("insert snapshot");
        }
        // Large rows ensure one batch frees enough whole pages to meet the
        // cap. SQLite still keeps those pages allocated until VACUUM.
        store
            .conn
            .execute(
                "UPDATE usage_snapshots SET source = ?1",
                ["x".repeat(16_384)],
            )
            .expect("expand snapshots");
        let initial_size = store.get_db_size().expect("initial size");
        let max_size = initial_size * 3 / 4;
        let policy = RetentionPolicy::default().with_max_size(max_size);

        let preview = store.prune(&policy, true).expect("preview size policy");
        assert!(preview.size_limit_triggered);
        assert_eq!(preview.detailed_deleted, 100);
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 300);
        assert_eq!(store.count_rows("prune_history").unwrap(), 0);

        let result = store.prune(&policy, false).expect("prune by size");

        assert!(result.size_limit_triggered);
        assert_eq!(result.detailed_deleted, 100);
        assert_eq!(result.aggregates_deleted, 0);
        assert_eq!(store.count_rows("usage_snapshots").expect("rows"), 200);
        let remaining = store
            .get_snapshots(&Provider::Codex, now - Duration::days(1), now)
            .expect("remaining snapshots");
        assert_eq!(remaining.len(), 200);
        assert_eq!(remaining[0].fetched_at, now);
        assert_eq!(remaining[199].fetched_at, now - Duration::minutes(199));
        assert!(store.get_db_size().expect("compacted size") <= max_size);
        assert!(result.bytes_freed > 0);
        let recorded_deleted: i64 = store
            .conn
            .query_row("SELECT detailed_deleted FROM prune_history", [], |row| {
                row.get(0)
            })
            .expect("prune audit count");
        assert_eq!(recorded_deleted, 100);
    }

    #[test]
    fn size_limit_orders_offset_instants_nanoseconds_and_equal_ids() {
        let store = open_temp_store();
        let insert = |raw: &str| {
            store.conn.execute(
                "INSERT INTO usage_snapshots(provider, source, fetched_at) VALUES ('codex', hex(zeroblob(8192)), ?1)",
                [raw],
            ).unwrap();
        };
        for _ in 0..98 {
            insert("2026-03-07T00:00:00Z");
        }
        // The two boundary observations at 02:00Z tie. Only the lower ID fits
        // into the first batch, even though the higher ID sorts earlier as text.
        for raw in [
            "2026-03-09T00:59:59.999999999+23:00",
            "2026-03-08T23:00:00+21:00",
            "2026-03-07T03:00:00-23:00",
            "2026-03-07T03:00:00.000000001-23:00",
            "2027-01-20T00:00:00Z",
            "invalid-timestamp",
        ] {
            insert(raw);
        }
        let policy = RetentionPolicy::default().with_max_size(store.get_db_size().unwrap() * 3 / 4);
        assert!(store.prune(&policy, false).is_err());
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 104);
        assert_eq!(store.count_rows("prune_history").unwrap(), 0);
        store
            .conn
            .execute("DELETE FROM usage_snapshots WHERE id = 104", [])
            .unwrap();
        for dry_run in [true, false] {
            assert_eq!(store.prune(&policy, dry_run).unwrap().detailed_deleted, 100);
            assert_eq!(
                store.count_rows("usage_snapshots").unwrap(),
                if dry_run { 103 } else { 3 }
            );
        }
        let first_id: i64 = store
            .conn
            .query_row("SELECT MIN(id) FROM usage_snapshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(first_id, 101);
    }

    #[test]
    fn size_limit_reuses_existing_free_pages_without_deleting_history() {
        let store = open_temp_store();
        store
            .record_snapshot(&make_snapshot(Utc::now(), 50.0), &Provider::Codex)
            .expect("insert snapshot");
        store
            .conn
            .execute(
                "UPDATE usage_snapshots SET source = ?1",
                ["x".repeat(65_536)],
            )
            .expect("expand snapshot");
        store
            .conn
            .execute("UPDATE usage_snapshots SET source = 'test'", [])
            .expect("release overflow pages");
        let max_size = store.get_live_db_size().expect("live pages") + 4096;
        assert!(store.get_db_size().expect("allocated size") > max_size);

        let result = store
            .prune(&RetentionPolicy::default().with_max_size(max_size), false)
            .expect("prune free pages");

        assert!(result.size_limit_triggered);
        assert_eq!(result.detailed_deleted, 0);
        assert_eq!(store.count_rows("usage_snapshots").expect("rows"), 1);
        assert!(store.get_db_size().expect("compacted size") <= max_size);
    }

    #[test]
    fn size_limit_reports_aggregate_deletions() {
        let store = open_temp_store();
        let now = Utc::now().date_naive();
        for day in 0..300 {
            store
                .conn
                .execute(
                    "INSERT INTO daily_aggregates (provider, date, sample_count, account_email)
                     VALUES ('codex', ?1, 1, ?2)",
                    params![(now - Duration::days(day)).to_string(), "x".repeat(16_384)],
                )
                .expect("insert aggregate");
        }
        let max_size = store.get_db_size().expect("initial size") * 3 / 4;

        let result = store
            .prune(&RetentionPolicy::default().with_max_size(max_size), false)
            .expect("prune aggregates by size");

        assert_eq!(result.detailed_deleted, 0);
        assert_eq!(result.aggregates_deleted, 100);
        assert_eq!(store.count_rows("daily_aggregates").expect("rows"), 200);
        assert!(store.get_db_size().expect("compacted size") <= max_size);
    }

    #[test]
    fn preview_includes_newly_compacted_summaries_that_also_expire() {
        let store = open_temp_store();
        store
            .record_snapshot(
                &make_snapshot(Utc::now() - Duration::days(40), 70.0),
                &Provider::Codex,
            )
            .unwrap();
        let policy = RetentionPolicy::default()
            .with_detailed_days(5)
            .with_aggregate_days(30);
        for preview in [true, false] {
            let result = store.prune(&policy, preview).unwrap();
            assert_eq!(result.aggregates_created, 1);
            assert_eq!(result.aggregates_deleted, 1);
            assert_eq!(result.detailed_deleted, 1);
        }
    }

    #[test]
    fn maybe_prune_respects_interval() {
        let store = open_temp_store();
        let policy = RetentionPolicy::default()
            .with_detailed_days(5)
            .with_aggregate_days(10);

        // First run should happen (no history)
        let result1 = store.maybe_prune(&policy).expect("maybe prune 1");
        assert!(result1.is_some());

        // Second run immediately after should be skipped
        let result2 = store.maybe_prune(&policy).expect("maybe prune 2");
        assert!(result2.is_none());

        // Force update last prune time to be old
        store
            .conn
            .execute(
                "UPDATE prune_history SET pruned_at = ?1",
                [(Utc::now() - Duration::hours(25)).to_rfc3339()],
            )
            .expect("update prune time");

        // Third run should happen
        let result3 = store.maybe_prune(&policy).expect("maybe prune 3");
        assert!(result3.is_some());
    }
}
