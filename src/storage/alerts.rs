//! Durable quota alert events and transactional monitor checkpoints.
//!
//! Events contain the typed observation shown to the user. Internal account
//! scope keys live only in checkpoints and event fingerprints, never in query
//! results. Readers can inspect an older database without applying migrations.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::provider::Provider;
use crate::core::quota_alerts::{
    AlertCondition, AlertOrigin, PendingQuotaAlert, QuotaAlert, QuotaAlertCheckpoint,
};
use crate::error::{CautError, Result};

const DOCUMENT_VERSION: i64 = 1;

// Insertion high-water mark, exclusive detection position, and requested size.
type PageBounds = (i64, Option<(DateTime<Utc>, i64)>, u16);

/// The two quota conditions recorded by the monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertKind {
    Threshold,
    Forecast,
}

impl AlertKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Threshold => "threshold",
            Self::Forecast => "forecast",
        }
    }
}

impl std::str::FromStr for AlertKind {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "threshold" => Ok(Self::Threshold),
            "forecast" => Ok(Self::Forecast),
            _ => Err("Alert kind must be threshold or forecast".to_string()),
        }
    }
}

/// Exact-match filters; time bounds are inclusive and refer to detection time.
#[derive(Debug, Clone, Default)]
pub struct AlertFilter {
    pub provider: Option<Provider>,
    pub account: Option<String>,
    pub kind: Option<AlertKind>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: Option<usize>,
}

impl AlertFilter {
    /// Validate bounds before reading the database or opening export output.
    ///
    /// # Errors
    /// Returns an error for reversed dates, an empty account, or an invalid limit.
    pub fn validate(&self) -> Result<()> {
        if self
            .since
            .zip(self.until)
            .is_some_and(|(from, to)| from > to)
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
        if self
            .limit
            .is_some_and(|limit| limit == 0 || i64::try_from(limit).is_err())
        {
            return Err(CautError::Config(
                "Alert limit must be a positive integer".into(),
            ));
        }
        Ok(())
    }
}

/// A saved detection, not a claim that a provider is still near its limit.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedAlert {
    pub id: i64,
    pub recorded_at: DateTime<Utc>,
    pub origin: AlertOrigin,
    #[serde(flatten)]
    pub alert: QuotaAlert,
}

/// Alert operations on the same connection used for usage history.
pub struct AlertHistory<'a> {
    conn: &'a Connection,
}

impl<'a> AlertHistory<'a> {
    #[must_use]
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Whether this database has received the alert-history migration.
    ///
    /// # Errors
    /// Returns a database error if schema metadata cannot be read.
    pub fn is_available(&self) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'quota_alert_events')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| db_error("read alert schema", error))
    }

    /// Read matching alerts, newest detection first, with a stable ID tie-break.
    ///
    /// # Errors
    /// Returns an error for invalid filters, corrupt saved alerts, or query failure.
    pub fn list(&self, filter: &AlertFilter) -> Result<Vec<RecordedAlert>> {
        let mut alerts = Vec::new();
        self.visit(filter, |alert| {
            alerts.push(alert);
            Ok(())
        })?;
        Ok(alerts)
    }

    /// Read one bounded keyset page and a lookahead row from the caller's snapshot.
    pub(crate) fn page(
        &self,
        filter: &AlertFilter,
        max_id: i64,
        before: Option<(DateTime<Utc>, i64)>,
        limit: u16,
    ) -> Result<Vec<RecordedAlert>> {
        filter.validate()?;
        if !(1..=1000).contains(&limit) || max_id < 0 {
            return Err(CautError::Config("Invalid alert page bounds".into()));
        }
        let (sql, values) = query(filter, Some((max_id, before, limit)))?;
        let mut statement = self
            .conn
            .prepare(&sql)
            .map_err(|e| db_error("query alert page", e))?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(values))
            .map_err(|e| db_error("read alert page", e))?;
        let mut alerts = Vec::new();
        while let Some(row) = rows.next().map_err(|e| db_error("read alert row", e))? {
            alerts.push(decode_row(row)?);
        }
        Ok(alerts)
    }

    /// Stream matching alerts without loading the entire history into memory.
    /// Older databases with no alert table produce an empty result.
    ///
    /// # Errors
    /// Returns an error for invalid filters, corrupt rows, database failures, or
    /// an error from the visitor. A single query provides one `SQLite` read snapshot.
    pub fn visit(
        &self,
        filter: &AlertFilter,
        mut visitor: impl FnMut(RecordedAlert) -> Result<()>,
    ) -> Result<usize> {
        filter.validate()?;
        if !self.is_available()? {
            return Ok(0);
        }
        let (sql, values) = query(filter, None)?;
        let mut statement = self
            .conn
            .prepare(&sql)
            .map_err(|e| db_error("query alerts", e))?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(values))
            .map_err(|e| db_error("read alerts", e))?;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(|e| db_error("read alert row", e))? {
            visitor(decode_row(row)?)?;
            count += 1;
        }
        Ok(count)
    }

    /// Lock before loading the checkpoint, then commit decisions and state in
    /// one transaction. Recovery/reset transitions are saved even with no alert.
    pub(crate) fn observe(
        &self,
        config_key: &str,
        origin: AlertOrigin,
        now: DateTime<Utc>,
        recovered: &[PendingQuotaAlert],
        evaluate: impl FnOnce(
            Option<QuotaAlertCheckpoint>,
        ) -> Result<(QuotaAlertCheckpoint, Vec<QuotaAlert>)>,
    ) -> Result<Vec<QuotaAlert>> {
        let tx = Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)
            .map_err(|e| db_error("begin alert observation", e))?;
        // Checkpoints are cooldown state, not historical evidence. Keep the
        // event log while discarding policies no monitor has used for a day.
        let cutoff = now
            .checked_sub_signed(Duration::days(1))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        tx.execute(
            "DELETE FROM quota_alert_checkpoints WHERE updated_at_ms < ?1",
            [cutoff.timestamp_millis()],
        )
        .map_err(|e| db_error("expire alert checkpoints", e))?;
        let saved: Option<String> = tx
            .query_row(
                "SELECT state_json FROM quota_alert_checkpoints WHERE config_key = ?1",
                [config_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| db_error("read alert checkpoint", e))?;
        let checkpoint = saved
            .map(|json| serde_json::from_str(&json).map_err(|_| invalid_saved("checkpoint")))
            .transpose()?;
        let (checkpoint, alerts) = evaluate(checkpoint)?;
        // These detections already reached live delivery while storage was
        // unavailable. Save their original detection times with the checkpoint,
        // but never return them for another desktop/webhook/terminal delivery.
        for pending in recovered {
            insert_alert(&tx, &pending.alert, origin, pending.detected_at)?;
        }
        let mut recorded = Vec::new();
        for alert in alerts {
            if insert_alert(&tx, &alert, origin, now)? {
                recorded.push(alert);
            }
        }
        let state = serde_json::to_string(&checkpoint)?;
        tx.execute(
            "INSERT INTO quota_alert_checkpoints (config_key, updated_at_ms, state_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(config_key) DO UPDATE SET updated_at_ms = excluded.updated_at_ms,
                 state_json = excluded.state_json",
            params![config_key, now.timestamp_millis(), state],
        )
        .map_err(|e| db_error("save alert checkpoint", e))?;
        tx.commit()
            .map_err(|e| db_error("commit alert observation", e))?;
        Ok(recorded)
    }
}

fn query(
    filter: &AlertFilter,
    page: Option<PageBounds>,
) -> Result<(String, Vec<rusqlite::types::Value>)> {
    use rusqlite::types::Value;

    let mut sql = "SELECT id, recorded_at_ms, origin, document_version, alert_json
                   FROM quota_alert_events WHERE 1 = 1"
        .to_string();
    let mut values = Vec::new();
    for (column, value) in [
        (
            "provider",
            filter.provider.map(|p| p.cli_name().to_string()),
        ),
        ("account", filter.account.clone()),
        ("kind", filter.kind.map(|k| k.as_str().to_string())),
    ] {
        if let Some(value) = value {
            // Column names are fixed literals, never supplied by the caller.
            sql.push_str(" AND ");
            sql.push_str(column);
            sql.push_str(" = ?");
            values.push(Value::Text(value));
        }
    }
    if let Some(since) = filter.since {
        sql.push_str(" AND recorded_at_ms >= ?");
        values.push(Value::Integer(since.timestamp_millis()));
    }
    if let Some(until) = filter.until {
        sql.push_str(" AND recorded_at_ms <= ?");
        values.push(Value::Integer(until.timestamp_millis()));
    }
    if let Some((max_id, before, _)) = page {
        sql.push_str(" AND id <= ?");
        values.push(Value::Integer(max_id));
        if let Some((at, id)) = before {
            sql.push_str(" AND (recorded_at_ms, id) < (?, ?)");
            values.push(Value::Integer(at.timestamp_millis()));
            values.push(Value::Integer(id));
        }
    }
    sql.push_str(" ORDER BY recorded_at_ms DESC, id DESC");
    let limit = page.map_or(filter.limit, |(_, _, limit)| Some(usize::from(limit) + 1));
    if let Some(limit) = limit {
        sql.push_str(" LIMIT ?");
        values.push(Value::Integer(i64::try_from(limit).map_err(|_| {
            CautError::Config("Alert limit is too large".into())
        })?));
    }
    Ok((sql, values))
}

fn insert_alert(
    conn: &Connection,
    alert: &QuotaAlert,
    origin: AlertOrigin,
    now: DateTime<Utc>,
) -> Result<bool> {
    validate_alert(alert)?;
    let (kind, level) = match alert.condition {
        AlertCondition::Threshold { percent } => (AlertKind::Threshold, u32::from(percent)),
        AlertCondition::Forecast { within_minutes, .. } => (AlertKind::Forecast, within_minutes),
    };
    let event_key = hex::encode(Sha256::digest(serde_json::to_vec(&serde_json::json!([
        alert.scope_key,
        alert.observed_at,
        alert.resets_at,
        kind,
        level
    ]))?));
    let inserted = conn
        .execute(
            "INSERT INTO quota_alert_events
         (event_key, recorded_at_ms, observed_at_ms, provider, source, account, quota,
          kind, origin, document_version, alert_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(event_key) DO NOTHING",
            params![
                event_key,
                now.timestamp_millis(),
                alert.observed_at.timestamp_millis(),
                alert.provider,
                alert.source,
                alert.account,
                alert.quota,
                kind.as_str(),
                origin.as_str(),
                DOCUMENT_VERSION,
                serde_json::to_string(alert)?,
            ],
        )
        .map_err(|e| db_error("record quota alert", e))?;
    Ok(inserted == 1)
}

fn validate_alert(alert: &QuotaAlert) -> Result<()> {
    let valid_condition = match alert.condition {
        AlertCondition::Threshold { percent } => (1..=100).contains(&percent),
        AlertCondition::Forecast {
            within_minutes,
            seconds,
        } => within_minutes > 0 && seconds.is_finite() && seconds >= 0.0,
    };
    if !valid_condition
        || !alert.used_percent.is_finite()
        || alert.used_percent < 0.0
        || alert.provider.is_empty()
        || alert.source.is_empty()
        || alert.quota.is_empty()
    {
        return Err(invalid_saved("observation"));
    }
    Ok(())
}

fn decode_row(row: &rusqlite::Row<'_>) -> Result<RecordedAlert> {
    let id: i64 = row.get(0).map_err(|e| db_error("read alert ID", e))?;
    let millis: i64 = row.get(1).map_err(|e| db_error("read alert time", e))?;
    let origin: String = row.get(2).map_err(|e| db_error("read alert origin", e))?;
    let version: i64 = row.get(3).map_err(|e| db_error("read alert version", e))?;
    if version != DOCUMENT_VERSION {
        return Err(CautError::Config(format!(
            "Alert {id} uses an unsupported document version"
        )));
    }
    let json: String = row.get(4).map_err(|e| db_error("read alert document", e))?;
    let alert: QuotaAlert = serde_json::from_str(&json).map_err(|_| invalid_saved("document"))?;
    validate_alert(&alert)?;
    let recorded_at =
        DateTime::from_timestamp_millis(millis).ok_or_else(|| invalid_saved("time"))?;
    let origin = match origin.as_str() {
        "watch" => AlertOrigin::Watch,
        "daemon" => AlertOrigin::Daemon,
        _ => return Err(invalid_saved("origin")),
    };
    Ok(RecordedAlert {
        id,
        recorded_at,
        origin,
        alert,
    })
}

fn invalid_saved(part: &str) -> CautError {
    // No rejected JSON values or private checkpoint keys enter diagnostics.
    CautError::Config(format!("Invalid saved quota alert {part}"))
}

fn db_error(operation: &str, error: rusqlite::Error) -> CautError {
    CautError::Other(anyhow::Error::new(error).context(operation.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::HistoryStore;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn alert(provider: &str, account: &str, at: DateTime<Utc>) -> QuotaAlert {
        QuotaAlert {
            provider: provider.into(),
            source: "oauth".into(),
            account: Some(account.into()),
            quota: "primary".into(),
            observed_at: at,
            used_percent: 90.0,
            resets_at: Some(at + Duration::hours(1)),
            condition: AlertCondition::Threshold { percent: 85 },
            scope_key: serde_json::json!([provider, account, "oauth", "primary"]).to_string(),
        }
    }

    fn checkpoint() -> QuotaAlertCheckpoint {
        serde_json::from_str(r#"{"version":1,"states":[]}"#).unwrap()
    }

    fn record(
        history: &AlertHistory<'_>,
        at: DateTime<Utc>,
        alerts: Vec<QuotaAlert>,
    ) -> Vec<QuotaAlert> {
        history
            .observe("test-policy", AlertOrigin::Watch, at, &[], |_| {
                Ok((checkpoint(), alerts))
            })
            .unwrap()
    }

    #[test]
    fn queries_filter_exact_accounts_kinds_and_inclusive_detection_times() {
        let store = HistoryStore::open_in_memory().unwrap();
        let history = store.alert_history();
        let special = "work' OR 1=1 --";
        record(&history, now(), vec![alert("claude", "ordinary", now())]);
        let at = now() + Duration::minutes(1);
        let mut forecast = alert("claude", special, at);
        forecast.condition = AlertCondition::Forecast {
            within_minutes: 30,
            seconds: 1200.0,
        };
        record(&history, at, vec![forecast, alert("codex", special, at)]);

        let selected = history
            .list(&AlertFilter {
                provider: Some(Provider::Claude),
                account: Some(special.into()),
                kind: Some(AlertKind::Forecast),
                since: Some(at),
                until: Some(at),
                ..AlertFilter::default()
            })
            .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].alert.account.as_deref(), Some(special));
        let latest = history
            .list(&AlertFilter {
                limit: Some(2),
                ..AlertFilter::default()
            })
            .unwrap();
        assert_eq!(latest.len(), 2);
        assert!(
            latest[0].id > latest[1].id,
            "same-time alerts use insertion order"
        );
        assert_eq!(latest[0].alert.provider, "codex");
        assert!(
            history
                .list(&AlertFilter {
                    account: Some("work".into()),
                    ..AlertFilter::default()
                })
                .unwrap()
                .is_empty()
        );
        assert!(
            history
                .list(&AlertFilter {
                    limit: Some(0),
                    ..AlertFilter::default()
                })
                .is_err()
        );
        assert!(
            history
                .list(&AlertFilter {
                    since: Some(at),
                    until: Some(now()),
                    ..AlertFilter::default()
                })
                .is_err()
        );
    }

    #[test]
    fn identical_event_is_idempotent_without_merging_different_conditions() {
        let store = HistoryStore::open_in_memory().unwrap();
        let history = store.alert_history();
        let original = alert("claude", "work", now());
        assert_eq!(record(&history, now(), vec![original.clone()]).len(), 1);
        assert!(
            record(
                &history,
                now() + Duration::seconds(1),
                vec![original.clone()]
            )
            .is_empty()
        );
        let mut forecast = original;
        forecast.condition = AlertCondition::Forecast {
            within_minutes: 10,
            seconds: 60.0,
        };
        assert_eq!(record(&history, now(), vec![forecast]).len(), 1);
        let alerts = history.list(&AlertFilter::default()).unwrap();
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().all(|alert| alert.recorded_at == now()));
    }

    #[test]
    fn invalid_events_roll_back_the_entire_batch_and_checkpoint() {
        let store = HistoryStore::open_in_memory().unwrap();
        let history = store.alert_history();
        let valid = alert("claude", "work", now());
        let mut invalid = valid.clone();
        invalid.used_percent = f64::NAN;
        assert!(
            history
                .observe("test-policy", AlertOrigin::Watch, now(), &[], |_| {
                    Ok((checkpoint(), vec![valid, invalid]))
                })
                .is_err()
        );
        assert!(history.list(&AlertFilter::default()).unwrap().is_empty());
        let count: i64 = history
            .conn
            .query_row("SELECT COUNT(*) FROM quota_alert_checkpoints", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn older_databases_can_be_read_without_migrating() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE existing_history (id INTEGER); PRAGMA query_only = 1;")
            .unwrap();
        let history = AlertHistory::new(&connection);
        assert!(!history.is_available().unwrap());
        assert!(history.list(&AlertFilter::default()).unwrap().is_empty());
        let tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn saved_documents_whitelist_output_fields_and_redact_parse_failures() {
        let store = HistoryStore::open_in_memory().unwrap();
        let history = store.alert_history();
        let alert = alert("claude", "work", now());
        record(&history, now(), vec![alert.clone()]);
        let mut value = serde_json::to_value(&alert).unwrap();
        value["unknownProviderMetadata"] = "secret-marker".into();
        value["scopeKey"] = "secret-marker".into();
        history
            .conn
            .execute(
                "UPDATE quota_alert_events SET alert_json = ?1",
                [value.to_string()],
            )
            .unwrap();
        let output =
            serde_json::to_string(&history.list(&AlertFilter::default()).unwrap()).unwrap();
        assert!(!output.contains("secret-marker"));
        value["usedPercent"] = "secret-marker".into();
        history
            .conn
            .execute(
                "UPDATE quota_alert_events SET alert_json = ?1",
                [value.to_string()],
            )
            .unwrap();
        let error = history
            .list(&AlertFilter::default())
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret-marker"));
        assert!(error.contains("Invalid saved quota alert document"));
    }
}
