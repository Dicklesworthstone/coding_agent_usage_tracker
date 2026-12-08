//! Transactional budget detections and private monitor checkpoints.
//!
//! Every observer takes the writer lock before loading state. An event becomes
//! eligible for delivery only after its checkpoint and public document commit.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::core::budget_alerts::{BudgetAlert, BudgetAlertCheckpoint, invalid, valid_fingerprint};
use crate::core::provider::Provider;
use crate::core::quota_alerts::AlertOrigin;
use crate::error::{CautError, Result};

const DOCUMENT_VERSION: i64 = 1;
const MAX_HISTORY_LIMIT: u32 = 1_000;

// Insertion high-water mark, exclusive detection position, and requested size.
type PageBounds = (i64, Option<(DateTime<Utc>, i64)>, u16);

/// Inclusive detection-time bounds and exact account labels. A provider filter
/// includes both that provider's own budgets and aggregate budgets containing it.
#[derive(Debug, Clone)]
pub struct BudgetAlertFilter {
    pub provider: Option<Provider>,
    pub account: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: u32,
}

impl Default for BudgetAlertFilter {
    fn default() -> Self {
        Self {
            provider: None,
            account: None,
            since: None,
            until: None,
            limit: 100,
        }
    }
}

impl BudgetAlertFilter {
    /// Validate query bounds before inspecting storage.
    ///
    /// # Errors
    /// Returns an error for an empty account, reversed dates or a limit outside
    /// the supported range of 1 through 1000 detections.
    pub fn validate(&self) -> Result<()> {
        if self
            .since
            .zip(self.until)
            .is_some_and(|(since, until)| since > until)
        {
            return Err(CautError::Config(
                "--since must not be after --until".into(),
            ));
        }
        if self
            .account
            .as_ref()
            .is_some_and(|account| account.trim().is_empty())
        {
            return Err(CautError::Config("--account must not be empty".into()));
        }
        if !(1..=MAX_HISTORY_LIMIT).contains(&self.limit) {
            return Err(CautError::Config(
                "Budget alert limit must be between 1 and 1000".into(),
            ));
        }
        Ok(())
    }
}

/// A saved detection, not a delivery receipt or a claim of current budget health.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedBudgetAlert {
    pub id: i64,
    pub detected_at: DateTime<Utc>,
    pub origin: AlertOrigin,
    #[serde(flatten)]
    pub alert: BudgetAlert,
}

/// Budget history operations on an existing connection. Construction and
/// queries neither migrate the database nor modify its journal mode.
pub struct BudgetHistory<'a> {
    conn: &'a Connection,
}

impl<'a> BudgetHistory<'a> {
    #[must_use]
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Whether this database has received the budget-alert migration.
    ///
    /// # Errors
    /// Returns an error if schema metadata cannot be read.
    pub fn is_available(&self) -> Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'budget_alert_events')",
            [], |row| row.get(0),
        ).map_err(|error| db_error("read budget alert schema", error))
    }

    /// Read bounded matching detections, newest first with stable ID ordering.
    /// A database predating budget alerts returns an empty result.
    ///
    /// # Errors
    /// Returns an error for invalid filters, corrupt documents or database errors.
    pub fn list(&self, filter: &BudgetAlertFilter) -> Result<Vec<RecordedBudgetAlert>> {
        filter.validate()?;
        if !self.is_available()? {
            return Ok(Vec::new());
        }
        self.read_query(query(filter, None))
    }

    /// Read one bounded keyset page and a lookahead row from the caller's snapshot.
    pub(crate) fn page(
        &self,
        filter: &BudgetAlertFilter,
        max_id: i64,
        before: Option<(DateTime<Utc>, i64)>,
        limit: u16,
    ) -> Result<Vec<RecordedBudgetAlert>> {
        filter.validate()?;
        if !(1..=1000).contains(&limit) || max_id < 0 {
            return Err(CautError::Config("Invalid budget alert page bounds".into()));
        }
        self.read_query(query(filter, Some((max_id, before, limit))))
    }

    fn read_query(
        &self,
        (sql, values): (String, Vec<rusqlite::types::Value>),
    ) -> Result<Vec<RecordedBudgetAlert>> {
        let mut statement = self
            .conn
            .prepare(&sql)
            .map_err(|error| db_error("query budget alerts", error))?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(values))
            .map_err(|error| db_error("read budget alerts", error))?;
        let mut alerts = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| db_error("read budget alert row", error))?
        {
            alerts.push(decode_row(row)?);
        }
        Ok(alerts)
    }

    pub(crate) fn observe(
        &self,
        namespace: &str,
        origin: AlertOrigin,
        evaluate: impl FnOnce(
            Option<BudgetAlertCheckpoint>,
        ) -> Result<(BudgetAlertCheckpoint, Vec<BudgetAlert>)>,
    ) -> Result<Vec<BudgetAlert>> {
        if !valid_fingerprint(namespace) {
            return Err(invalid("configuration namespace"));
        }
        let tx = Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)
            .map_err(|error| db_error("begin budget observation", error))?;
        let checkpoint = read_checkpoint(&tx, namespace)?;
        let (checkpoint, alerts) = evaluate(checkpoint)?;
        checkpoint.validate()?;
        let now = checkpoint
            .last_report_at
            .ok_or_else(|| invalid("checkpoint clock"))?;
        for alert in &alerts {
            insert_alert(&tx, alert, origin, now)?;
        }
        tx.execute(
            "INSERT INTO budget_alert_checkpoints (config_key, document_version, state_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(config_key) DO UPDATE SET document_version = excluded.document_version,
                 state_json = excluded.state_json",
            params![
                namespace,
                DOCUMENT_VERSION,
                serde_json::to_string(&checkpoint)?
            ],
        )
        .map_err(|error| db_error("save budget checkpoint", error))?;
        tx.commit()
            .map_err(|error| db_error("commit budget observation", error))?;
        Ok(alerts)
    }
}

fn read_checkpoint(conn: &Connection, namespace: &str) -> Result<Option<BudgetAlertCheckpoint>> {
    let saved: Option<(i64, String)> = conn.query_row(
        "SELECT document_version, state_json FROM budget_alert_checkpoints WHERE config_key = ?1",
        [namespace], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(|error| db_error("read budget checkpoint", error))?;
    let Some((version, json)) = saved else {
        return Ok(None);
    };
    if version != DOCUMENT_VERSION {
        return Err(invalid("checkpoint version"));
    }
    let checkpoint: BudgetAlertCheckpoint =
        serde_json::from_str(&json).map_err(|_| invalid("checkpoint"))?;
    checkpoint.validate()?;
    if checkpoint.last_report_at.is_none() {
        return Err(invalid("checkpoint clock"));
    }
    Ok(Some(checkpoint))
}

fn insert_alert(
    conn: &Connection,
    alert: &BudgetAlert,
    origin: AlertOrigin,
    now: DateTime<Utc>,
) -> Result<()> {
    alert.validate()?;
    conn.execute(
        "INSERT INTO budget_alert_events
         (event_id, detected_at_s, detected_at_ns, provider, providers_json, account,
          health, origin, document_version, alert_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            alert.event_id,
            now.timestamp(),
            now.timestamp_subsec_nanos(),
            alert.provider,
            serde_json::to_string(&alert.providers)?,
            alert.account,
            alert.health.name(),
            origin.as_str(),
            DOCUMENT_VERSION,
            serde_json::to_string(alert)?
        ],
    )
    .map_err(|error| db_error("record budget alert", error))?;
    Ok(())
}

fn query(
    filter: &BudgetAlertFilter,
    page: Option<PageBounds>,
) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut sql = "SELECT id, detected_at_s, detected_at_ns, origin, document_version,
                   event_id, provider, providers_json, account, health, alert_json
                   FROM budget_alert_events WHERE 1 = 1"
        .to_owned();
    let mut values = Vec::new();
    if let Some(provider) = filter.provider {
        sql.push_str(
            " AND (provider = ? OR (provider IS NULL AND EXISTS(
            SELECT 1 FROM json_each(providers_json) AS cohort WHERE cohort.value = ?)))",
        );
        values.push(Value::Text(provider.cli_name().to_owned()));
        values.push(Value::Text(provider.cli_name().to_owned()));
    }
    if let Some(account) = &filter.account {
        sql.push_str(" AND account = ?");
        values.push(Value::Text(account.clone()));
    }
    for (bound, condition) in [(filter.since, " >= "), (filter.until, " <= ")] {
        if let Some(bound) = bound {
            sql.push_str(" AND (detected_at_s, detected_at_ns)");
            sql.push_str(condition);
            sql.push_str("(?, ?)");
            values.push(Value::Integer(bound.timestamp()));
            values.push(Value::Integer(i64::from(bound.timestamp_subsec_nanos())));
        }
    }
    if let Some((max_id, before, _)) = page {
        sql.push_str(" AND id <= ?");
        values.push(Value::Integer(max_id));
        if let Some((at, id)) = before {
            sql.push_str(" AND (detected_at_s, detected_at_ns, id) < (?, ?, ?)");
            values.push(Value::Integer(at.timestamp()));
            values.push(Value::Integer(i64::from(at.timestamp_subsec_nanos())));
            values.push(Value::Integer(id));
        }
    }
    sql.push_str(" ORDER BY detected_at_s DESC, detected_at_ns DESC, id DESC LIMIT ?");
    values.push(Value::Integer(page.map_or_else(
        || i64::from(filter.limit),
        |(_, _, limit)| i64::from(limit) + 1,
    )));
    (sql, values)
}

fn decode_row(row: &rusqlite::Row<'_>) -> Result<RecordedBudgetAlert> {
    let read_error = |error| db_error("decode budget alert", error);
    let id: i64 = row.get(0).map_err(read_error)?;
    let seconds: i64 = row.get(1).map_err(read_error)?;
    let nanos: u32 = row.get(2).map_err(read_error)?;
    let origin: String = row.get(3).map_err(read_error)?;
    let version: i64 = row.get(4).map_err(read_error)?;
    if version != DOCUMENT_VERSION {
        return Err(invalid("document version"));
    }
    let event_id: String = row.get(5).map_err(read_error)?;
    let provider: Option<String> = row.get(6).map_err(read_error)?;
    let cohort: String = row.get(7).map_err(read_error)?;
    let account: Option<String> = row.get(8).map_err(read_error)?;
    let health: String = row.get(9).map_err(read_error)?;
    let document: String = row.get(10).map_err(read_error)?;
    let alert: BudgetAlert = serde_json::from_str(&document).map_err(|_| invalid("document"))?;
    let providers: Vec<String> =
        serde_json::from_str(&cohort).map_err(|_| invalid("provider cohort"))?;
    alert.validate()?;
    if id <= 0
        || event_id != alert.event_id
        || provider != alert.provider
        || providers != alert.providers
        || account != alert.account
        || health != alert.health.name()
    {
        return Err(invalid("document metadata"));
    }
    let detected_at =
        DateTime::from_timestamp(seconds, nanos).ok_or_else(|| invalid("detection clock"))?;
    let origin = match origin.as_str() {
        "watch" => AlertOrigin::Watch,
        "daemon" => AlertOrigin::Daemon,
        _ => return Err(invalid("origin")),
    };
    Ok(RecordedBudgetAlert {
        id,
        detected_at,
        origin,
        alert,
    })
}

fn db_error(operation: &str, error: rusqlite::Error) -> CautError {
    CautError::Other(anyhow::Error::new(error).context(operation.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    use crate::core::budget_alerts::{
        BudgetAlertDetails, BudgetAlertHealth, BudgetAlertPeriod, BudgetQuotaEvidence,
        QuotaBudgetAlert,
    };
    use crate::storage::run_migrations;

    fn clock() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T12:00:00.987654321Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn observation() -> BudgetAlert {
        BudgetAlert {
            event_id: "a".repeat(64),
            provider: Some("claude".into()),
            providers: Vec::new(),
            account: Some("work".into()),
            health: BudgetAlertHealth::Warning,
            details: BudgetAlertDetails::Quota(QuotaBudgetAlert {
                period: BudgetAlertPeriod::Daily,
                limit_percent: 80.0,
                observed_used_percent: Some(60.0),
                observed_at: Some(clock()),
                resets_at: Some(clock() + Duration::hours(1)),
                window_minutes: 1_440,
                window: Some("secondary".into()),
                scope: None,
                evidence: BudgetQuotaEvidence::Current,
                reached_threshold_percent: Some(75),
            }),
        }
    }

    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        run_migrations(&mut conn).unwrap();
        conn
    }

    #[test]
    fn old_read_only_databases_are_empty_without_schema_writes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "query_only", true).unwrap();
        let before = conn.total_changes();
        let history = BudgetHistory::new(&conn);
        assert!(!history.is_available().unwrap());
        assert_eq!(
            history.list(&BudgetAlertFilter::default()).unwrap().len(),
            0
        );
        assert_eq!(conn.total_changes(), before);
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn invalid_filters_are_rejected_even_without_alert_tables() {
        let conn = Connection::open_in_memory().unwrap();
        let history = BudgetHistory::new(&conn);
        for filter in [
            BudgetAlertFilter {
                limit: 0,
                ..BudgetAlertFilter::default()
            },
            BudgetAlertFilter {
                limit: 1_001,
                ..BudgetAlertFilter::default()
            },
            BudgetAlertFilter {
                limit: u32::MAX,
                ..BudgetAlertFilter::default()
            },
            BudgetAlertFilter {
                account: Some("  ".into()),
                ..BudgetAlertFilter::default()
            },
            BudgetAlertFilter {
                since: Some(clock()),
                until: Some(clock() - Duration::nanoseconds(1)),
                ..BudgetAlertFilter::default()
            },
        ] {
            assert!(history.list(&filter).is_err());
        }
    }

    #[test]
    fn typed_documents_round_trip_and_public_account_filters_are_exact() {
        let conn = database();
        let alert = observation();
        insert_alert(&conn, &alert, AlertOrigin::Daemon, clock()).unwrap();
        conn.pragma_update(None, "query_only", true).unwrap();
        let before = conn.total_changes();
        let history = BudgetHistory::new(&conn);
        let filter = BudgetAlertFilter {
            provider: Some(Provider::Claude),
            account: Some("work".into()),
            since: Some(clock()),
            until: Some(clock()),
            limit: 1,
        };
        let rows = history.list(&filter).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].detected_at, clock());
        assert_eq!(rows[0].origin, AlertOrigin::Daemon);
        assert_eq!(rows[0].alert.event_id, alert.event_id);
        let serialized = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(serialized["details"]["kind"], "quota");
        assert_eq!(
            serialized["detectedAt"],
            clock().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
        );
        let decoded: RecordedBudgetAlert = serde_json::from_value(serialized).unwrap();
        assert_eq!(decoded.alert.event_id, alert.event_id);
        assert_eq!(
            history
                .list(&BudgetAlertFilter {
                    account: Some("Work".into()),
                    ..filter
                })
                .unwrap()
                .len(),
            0
        );
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn corrupt_documents_and_disagreeing_metadata_are_not_silently_skipped() {
        for sql in [
            "UPDATE budget_alert_events SET alert_json = '{}'",
            "UPDATE budget_alert_events SET document_version = 99",
            "UPDATE budget_alert_events SET provider = 'codex'",
            "UPDATE budget_alert_events SET account = 'other'",
            "UPDATE budget_alert_events SET event_id = 'invalid'",
        ] {
            let conn = database();
            insert_alert(&conn, &observation(), AlertOrigin::Watch, clock()).unwrap();
            conn.execute(sql, []).unwrap();
            assert!(
                BudgetHistory::new(&conn)
                    .list(&BudgetAlertFilter::default())
                    .is_err()
            );
        }
    }

    #[test]
    fn unsupported_checkpoint_versions_never_reach_evaluation() {
        let conn = database();
        let namespace = "b".repeat(64);
        conn.execute("INSERT INTO budget_alert_checkpoints(config_key, document_version, state_json) VALUES (?1, 99, '{}')", [&namespace]).unwrap();
        let evaluated = std::cell::Cell::new(false);
        let result = BudgetHistory::new(&conn).observe(&namespace, AlertOrigin::Watch, |_| {
            evaluated.set(true);
            Err(invalid("unexpected evaluation"))
        });
        assert!(result.is_err());
        assert!(!evaluated.get());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM budget_alert_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}
