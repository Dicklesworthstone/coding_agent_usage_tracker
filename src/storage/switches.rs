//! Durable account selection events. Saved token IDs and observed native
//! accounts stay in distinct namespaces; credentials never enter this module.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};

use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::SwitchTrigger;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditAccount {
    pub id: String,
    pub label: Option<String>,
}

/// Only these measured values may enter rotation details. No provider payload,
/// token-store record, arbitrary metadata or raw error is persisted here.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchQuota {
    #[serde(rename = "minimumRemainingPercent")]
    pub minimum_remaining: f64,
    #[serde(rename = "fromUsedPercent")]
    pub from_used: Option<f64>,
    #[serde(rename = "toRemainingPercent")]
    pub to_remaining: Option<f64>,
    /// Exact measured window that authorized a forecast-triggered switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast: Option<SwitchForecast>,
}

/// The quota identity is separate from any provider-supplied display label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ForecastQuota {
    Primary,
    Secondary,
    Tertiary,
    Scoped,
    ProviderCost,
}

/// Bounded forecast evidence only; credentials and raw responses are excluded.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchForecast {
    pub quota: ForecastQuota,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub predicted_exhaustion_at: DateTime<Utc>,
    pub resets_at: DateTime<Utc>,
    pub horizon_minutes: u32,
    pub velocity_percent_per_hour: f64,
    pub used_percent: f64,
}

pub struct SwitchContext {
    pub origin: &'static str,
    pub operation: &'static str,
    pub trigger: SwitchTrigger,
    pub quota: Option<SwitchQuota>,
}

impl SwitchContext {
    pub const fn manual(origin: &'static str, operation: &'static str) -> Self {
        Self {
            origin,
            operation,
            trigger: SwitchTrigger::Manual,
            quota: None,
        }
    }
}

pub struct TokenSwitchAttempt<'a> {
    pub provider: Provider,
    pub previous: Option<&'a AuditAccount>,
    pub selected: Option<&'a AuditAccount>,
    pub requested_label: Option<&'a str>,
    pub context: &'a SwitchContext,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchEvent {
    #[serde(skip)]
    sequence: i64,
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub provider: String,
    pub scope: &'static str,
    pub origin: String,
    pub operation: String,
    pub trigger: String,
    pub status: String,
    pub from_account: Option<AuditAccount>,
    pub to_account: Option<AuditAccount>,
    pub requested_account: Option<String>,
    pub quota: Option<SwitchQuota>,
    pub failure_code: Option<String>,
}

pub struct SwitchFilter {
    pub provider: Option<Provider>,
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub limit: u32,
}

pub struct SwitchHistory<'a> {
    conn: &'a Connection,
}

impl<'a> SwitchHistory<'a> {
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Check persistent rotation limits while the caller owns the token-file
    /// writer lock. Manual changes count too, so another process or a restart
    /// cannot reset the cooldown. Initial account creation is not a rotation.
    ///
    /// # Errors
    /// Returns an error for invalid limits or unreadable audit storage.
    pub fn automatic_switch_blocker(
        &self,
        provider: Provider,
        now: DateTime<Utc>,
        cooldown_seconds: u32,
        max_switches_per_hour: u32,
    ) -> Result<Option<&'static str>> {
        if !(1..=86_400).contains(&cooldown_seconds) || !(1..=60).contains(&max_switches_per_hour) {
            return Err(CautError::Config("Invalid automatic switch limits".into()));
        }
        let mut statement = self
            .conn
            .prepare(
                "SELECT timestamp,completed_at,status,from_account_id,to_account_id,failure_code
                 FROM token_account_switch_log WHERE provider=?1 LIMIT 100001",
            )
            .map_err(audit_query_error)?;
        let rows = statement
            .query_map([provider.cli_name()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(audit_query_error)?;
        let mut latest = None;
        let mut count = 0;
        for (index, row) in rows.enumerate() {
            // Keep validation bounded without trusting any unexamined rows.
            if index == 100_000 {
                return Ok(Some(
                    "switch history exceeds the automatic validation limit of 100000 events",
                ));
            }
            let (started, completed, status, from, to, failure) = row.map_err(audit_query_error)?;
            let started = DateTime::parse_from_rfc3339(&started).ok();
            let completed = completed
                .as_deref()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
            let timing = started
                .zip(completed)
                .filter(|(start, end)| *start <= now && *end >= *start && *end <= now);
            let outcome_valid = match status.as_str() {
                "succeeded" => failure.is_none() && (from.is_some() || to.is_some()),
                "failed" => failure
                    .as_deref()
                    .is_some_and(|code| !code.trim().is_empty()),
                _ => false,
            };
            let identities_valid = [&from, &to]
                .into_iter()
                .flatten()
                .all(|id| !id.trim().is_empty());
            let Some((_, completed)) = timing.filter(|_| outcome_valid && identities_valid) else {
                return Ok(Some(
                    "switch history has an unfinished, future-dated, or inconsistent outcome; inspect caut switch log",
                ));
            };
            if status == "succeeded" && from.is_some() && to.is_some() && from != to {
                let completed = completed.with_timezone(&Utc);
                latest = Some(latest.map_or(completed, |last: DateTime<Utc>| last.max(completed)));
                if completed > now - chrono::Duration::hours(1) {
                    count += 1;
                }
            }
        }
        if latest
            .is_some_and(|last| now - last < chrono::Duration::seconds(i64::from(cooldown_seconds)))
        {
            return Ok(Some("a successful account switch is still in cooldown"));
        }
        Ok((count >= max_switches_per_hour)
            .then_some("the maximum successful switches per hour has been reached"))
    }

    /// Commit the intent before attempting the token file write. A terminated
    /// process leaves `pending`, never an invented success or failure.
    pub fn begin_token_switch(&self, attempt: &TokenSwitchAttempt<'_>) -> Result<i64> {
        let details = attempt
            .context
            .quota
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.conn
            .execute(
                "INSERT INTO token_account_switch_log
                 (timestamp, provider, from_account_id, from_label, to_account_id, to_label,
                  requested_label, origin, operation, trigger_type, trigger_details, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'pending')",
                params![
                    Utc::now().to_rfc3339(),
                    attempt.provider.cli_name(),
                    attempt.previous.map(|account| &account.id),
                    attempt
                        .previous
                        .and_then(|account| account.label.as_deref()),
                    attempt.selected.map(|account| &account.id),
                    attempt
                        .selected
                        .and_then(|account| account.label.as_deref()),
                    attempt.requested_label,
                    attempt.context.origin,
                    attempt.context.operation,
                    attempt.context.trigger.as_str(),
                    details,
                ],
            )
            .map_err(|error| CautError::Other(anyhow::anyhow!("record switch intent: {error}")))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The error code comes from caut's fixed error catalogue, never a message
    /// that could contain a provider response or a credential.
    pub fn finish_token_switch(&self, id: i64, failure_code: Option<&'static str>) -> Result<()> {
        let status = if failure_code.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        let changed = self
            .conn
            .execute(
                "UPDATE token_account_switch_log SET status = ?2, failure_code = ?3,
                    completed_at = ?4 WHERE id = ?1 AND status = 'pending'",
                params![id, status, failure_code, Utc::now().to_rfc3339()],
            )
            .map_err(|error| CautError::Other(anyhow::anyhow!("finish switch audit: {error}")))?;
        if changed != 1 {
            return Err(CautError::Config(
                "Switch audit intent is missing or already finalized".into(),
            ));
        }
        Ok(())
    }

    /// Filter each namespace before limiting, then merge chronologically.
    /// Reads older databases without requiring an upgrade or creating a table.
    pub fn list(&self, filter: &SwitchFilter) -> Result<Vec<SwitchEvent>> {
        if !(1..=10_000).contains(&filter.limit) || filter.since > filter.until {
            return Err(CautError::Config("Invalid switch history bounds".into()));
        }
        let mut events = Vec::new();
        if self.has_table("token_account_switch_log")? {
            let mut statement = self
                .conn
                .prepare(
                    "SELECT id, timestamp, provider, from_account_id, from_label,
                    to_account_id, to_label, requested_label, origin, operation,
                    trigger_type, trigger_details, status, failure_code
                 FROM token_account_switch_log
                 WHERE (?1 IS NULL OR provider = ?1)
                   AND julianday(timestamp) BETWEEN julianday(?2) AND julianday(?3)
                 ORDER BY julianday(timestamp) DESC, id DESC LIMIT ?4",
                )
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!("prepare token switch history: {error}"))
                })?;
            let rows = statement
                .query_map(
                    params![
                        filter.provider.map(Provider::cli_name),
                        filter.since.to_rfc3339(),
                        filter.until.to_rfc3339(),
                        filter.limit
                    ],
                    token_event,
                )
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!("query token switch history: {error}"))
                })?;
            for row in rows {
                events.push(row.map_err(|error| {
                    CautError::Other(anyhow::anyhow!("read token switch history: {error}"))
                })?);
            }
        }
        if self.has_table("switch_log")? {
            let mut statement = self
                .conn
                .prepare(
                    "SELECT s.id, s.timestamp, s.provider, s.from_account_id, a.label,
                    s.to_account_id, b.label, s.trigger_type, s.success, s.rollback
                 FROM switch_log s
                 LEFT JOIN accounts a ON a.id = s.from_account_id
                 LEFT JOIN accounts b ON b.id = s.to_account_id
                 WHERE (?1 IS NULL OR s.provider = ?1)
                   AND julianday(s.timestamp) BETWEEN julianday(?2) AND julianday(?3)
                 ORDER BY julianday(s.timestamp) DESC, s.id DESC LIMIT ?4",
                )
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!("prepare native switch history: {error}"))
                })?;
            let rows = statement
                .query_map(
                    params![
                        filter.provider.map(Provider::cli_name),
                        filter.since.to_rfc3339(),
                        filter.until.to_rfc3339(),
                        filter.limit
                    ],
                    native_event,
                )
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!("query native switch history: {error}"))
                })?;
            for row in rows {
                events.push(row.map_err(|error| {
                    CautError::Other(anyhow::anyhow!("read native switch history: {error}"))
                })?);
            }
        }
        events.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| b.sequence.cmp(&a.sequence))
                .then_with(|| b.scope.cmp(a.scope))
        });
        events.truncate(filter.limit as usize);
        Ok(events)
    }

    fn has_table(&self, name: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |row| row.get(0),
            )
            .map_err(|error| CautError::Other(anyhow::anyhow!("inspect switch history: {error}")))
    }
}

fn audit_query_error(error: rusqlite::Error) -> CautError {
    CautError::Other(anyhow::Error::new(error).context("inspect automatic switch history"))
}

fn account(row: &Row<'_>, id: usize, label: usize) -> rusqlite::Result<Option<AuditAccount>> {
    let id: Option<String> = row.get(id)?;
    let label = row.get(label)?;
    Ok(id.map(|id| AuditAccount { id, label }))
}

fn timestamp(row: &Row<'_>) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&row.get::<_, String>(1)?)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn token_event(row: &Row<'_>) -> rusqlite::Result<SwitchEvent> {
    let details: Option<String> = row.get(11)?;
    let quota = details
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(SwitchEvent {
        sequence: row.get(0)?,
        event_id: format!("token:{}", row.get::<_, i64>(0)?),
        timestamp: timestamp(row)?,
        provider: row.get(2)?,
        scope: "caut_default",
        origin: row.get(8)?,
        operation: row.get(9)?,
        trigger: row.get(10)?,
        status: row.get(12)?,
        from_account: account(row, 3, 4)?,
        to_account: account(row, 5, 6)?,
        requested_account: row.get(7)?,
        quota,
        failure_code: row.get(13)?,
    })
}

fn native_event(row: &Row<'_>) -> rusqlite::Result<SwitchEvent> {
    let success: bool = row.get(8)?;
    let rollback: bool = row.get(9)?;
    Ok(SwitchEvent {
        sequence: row.get(0)?,
        event_id: format!("native:{}", row.get::<_, i64>(0)?),
        timestamp: timestamp(row)?,
        provider: row.get(2)?,
        scope: "native_login",
        origin: "observation".into(),
        operation: if rollback {
            "rollback"
        } else {
            "credential_change"
        }
        .into(),
        trigger: row.get(7)?,
        status: if success { "succeeded" } else { "failed" }.into(),
        from_account: account(row, 3, 4)?,
        to_account: account(row, 5, 6)?,
        requested_account: None,
        quota: None,
        // Legacy details and error messages are untyped and may hold private
        // data. Expose the result without copying those fields into output.
        failure_code: (!success).then(|| "native_switch_failed".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::history_schema::run_migrations;
    use chrono::Duration;

    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        run_migrations(&mut conn).unwrap();
        conn
    }

    fn record(
        conn: &Connection,
        provider: Provider,
        status: &str,
        at: DateTime<Utc>,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        let completed = (status != "pending").then(|| at.to_rfc3339());
        let failure = (status == "failed").then_some("config_error");
        conn.execute(
            "INSERT INTO token_account_switch_log
             (timestamp,completed_at,provider,from_account_id,to_account_id,
              origin,operation,trigger_type,status,failure_code)
             VALUES (?1,?2,?3,?4,?5,'cli','use','manual',?6,?7)",
            params![
                at.to_rfc3339(),
                completed,
                provider.cli_name(),
                from,
                to,
                status,
                failure
            ],
        )
        .unwrap();
    }

    #[test]
    fn automatic_cooldown_counts_manual_switches_and_survives_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let now = Utc::now();
        {
            let mut conn = Connection::open(&path).unwrap();
            run_migrations(&mut conn).unwrap();
            record(
                &conn,
                Provider::Zai,
                "succeeded",
                now - Duration::seconds(60),
                Some("first"),
                Some("second"),
            );
        }
        let conn = Connection::open(&path).unwrap();
        let history = SwitchHistory::new(&conn);
        assert!(
            history
                .automatic_switch_blocker(Provider::Zai, now, 61, 5)
                .unwrap()
                .unwrap()
                .contains("cooldown")
        );
        assert_eq!(
            history
                .automatic_switch_blocker(Provider::Zai, now, 60, 5)
                .unwrap(),
            None
        );
        assert_eq!(
            history
                .automatic_switch_blocker(Provider::Claude, now, 600, 5)
                .unwrap(),
            None
        );
    }

    #[test]
    fn automatic_hourly_cap_uses_successful_transitions_and_exact_window_boundary() {
        let conn = database();
        let now = Utc::now();
        for age in [1000, 2000, 3599, 3600] {
            record(
                &conn,
                Provider::Zai,
                "succeeded",
                now - Duration::seconds(age),
                Some("first"),
                Some("second"),
            );
        }
        for (status, from, to) in [
            ("succeeded", None, Some("initial")),
            ("succeeded", Some("same"), Some("same")),
            ("succeeded", Some("removed"), None),
            ("failed", Some("first"), Some("second")),
        ] {
            record(&conn, Provider::Zai, status, now, from, to);
        }
        let history = SwitchHistory::new(&conn);
        assert!(
            history
                .automatic_switch_blocker(Provider::Zai, now, 1, 3)
                .unwrap()
                .unwrap()
                .contains("per hour")
        );
        assert_eq!(
            history
                .automatic_switch_blocker(Provider::Zai, now, 1, 4)
                .unwrap(),
            None
        );
    }

    #[test]
    fn automatic_switches_fail_closed_on_pending_future_or_ambiguous_audit() {
        let now = Utc::now();
        let past = (now - Duration::seconds(60)).to_rfc3339();
        let future = (now + Duration::nanoseconds(1)).to_rfc3339();
        for (column, value) in [
            ("status", Some("pending")),
            ("completed_at", None),
            ("completed_at", Some("not-a-timestamp")),
            ("completed_at", Some("2026-01-01 12:00:00")),
            ("completed_at", Some(future.as_str())),
            ("completed_at", Some(past.as_str())),
            ("timestamp", Some(future.as_str())),
            ("timestamp", Some("unknown")),
            ("failure_code", Some("unexpected_error")),
            ("from_account_id", Some("")),
        ] {
            let conn = database();
            record(
                &conn,
                Provider::Zai,
                "succeeded",
                now,
                Some("first"),
                Some("second"),
            );
            conn.execute(
                &format!("UPDATE token_account_switch_log SET {column}=?1"),
                [value],
            )
            .unwrap();
            assert!(
                SwitchHistory::new(&conn)
                    .automatic_switch_blocker(Provider::Zai, now, 1, 5)
                    .unwrap()
                    .unwrap()
                    .contains("inconsistent"),
                "{column}: {value:?}"
            );
        }
        let conn = database();
        record(&conn, Provider::Zai, "failed", now, Some("first"), None);
        conn.execute("UPDATE token_account_switch_log SET failure_code=NULL", [])
            .unwrap();
        assert!(
            SwitchHistory::new(&conn)
                .automatic_switch_blocker(Provider::Zai, now, 1, 5)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn automatic_audit_validation_never_trusts_history_beyond_its_work_bound() {
        let conn = database();
        let now = Utc::now();
        conn.execute(
            "WITH RECURSIVE numbers(value) AS (
                SELECT 1 UNION ALL SELECT value+1 FROM numbers WHERE value<100001)
             INSERT INTO token_account_switch_log
                (timestamp,completed_at,provider,to_account_id,origin,operation,trigger_type,status)
             SELECT ?1,?1,'zai','initial','cli','add','manual','succeeded' FROM numbers",
            [now.to_rfc3339()],
        )
        .unwrap();
        assert!(
            SwitchHistory::new(&conn)
                .automatic_switch_blocker(Provider::Zai, now, 1, 5)
                .unwrap()
                .unwrap()
                .contains("100000")
        );
    }
}
