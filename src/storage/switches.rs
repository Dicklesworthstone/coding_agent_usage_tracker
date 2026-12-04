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
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchQuota {
    #[serde(rename = "minimumRemainingPercent")]
    pub minimum_remaining: f64,
    #[serde(rename = "fromUsedPercent")]
    pub from_used: Option<f64>,
    #[serde(rename = "toRemainingPercent")]
    pub to_remaining: Option<f64>,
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
