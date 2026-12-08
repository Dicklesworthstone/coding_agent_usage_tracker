//! Read-only, bounded queries of durable alert detections for local APIs.
//!
//! A cursor freezes filters, detection bounds and the insertion high-water mark.
//! Every page uses a single SQLite read transaction; no query runs a detector,
//! migrates storage, or claims that a notification was delivered.

use std::path::Path;
use std::time::Duration as StdDuration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use super::models::RobotOutput;
use super::provider::Provider;
use super::quota_alerts::{AlertOrigin, QuotaAlert};
use crate::error::{CautError, Result};
use crate::storage::alerts::{AlertFilter, AlertHistory, AlertKind, RecordedAlert};
use crate::storage::budget_alerts::{BudgetAlertFilter, BudgetHistory, RecordedBudgetAlert};

const MAX_CURSOR_BYTES: usize = 4096;
const NOTE: &str = "Saved detections describe evidence when the monitor detected a condition. They are not current health, delivery receipts, or a complete record of conditions while monitoring was stopped. Pagination excludes later inserts; retention may remove older events.";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AlertFamily {
    #[default]
    Quota,
    Budget,
}

/// Omitted values use defaults; explicit nulls and unknown properties are errors.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertQuery {
    #[serde(default)]
    family: AlertFamily,
    #[serde(default, deserialize_with = "present_value")]
    provider: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    account: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    since: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    until: Option<String>,
    #[serde(default = "default_limit")]
    limit: u16,
    #[serde(default, deserialize_with = "present_value")]
    cursor: Option<String>,
}

const fn default_limit() -> u16 {
    100
}

fn present_value<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug)]
pub struct AlertRequest {
    family: AlertFamily,
    provider: Option<Provider>,
    account: Option<String>,
    kind: Option<AlertKind>,
    limit: u16,
    cursor: Cursor,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    filter: String,
    as_of: DateTime<Utc>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    max_id: Option<i64>,
    before: Option<(DateTime<Utc>, i64)>,
}

impl AlertQuery {
    pub(crate) fn resolve(&self, now: DateTime<Utc>) -> Result<AlertRequest> {
        if !(1..=1000).contains(&self.limit) {
            return Err(invalid("Alert limit must be between 1 and 1000"));
        }
        let provider = self
            .provider
            .as_deref()
            .map(|name| {
                Provider::from_cli_name(name).map_err(|_| invalid("Unknown alert provider"))
            })
            .transpose()?;
        if self.account.as_ref().is_some_and(|account| {
            account.trim().is_empty()
                || account.len() > 1024
                || account.chars().any(char::is_control)
        }) {
            return Err(invalid(
                "Alert account must be a nonempty label of at most 1024 bytes without control characters",
            ));
        }
        let kind = self
            .kind
            .as_deref()
            .map(str::parse::<AlertKind>)
            .transpose()
            .map_err(|message| invalid(&message))?;
        if self.family == AlertFamily::Budget && kind.is_some() {
            return Err(invalid(
                "The kind filter is available only for quota alerts",
            ));
        }
        let since = self
            .since
            .as_deref()
            .map(|value| parse_bound(value, false))
            .transpose()?;
        let until = self
            .until
            .as_deref()
            .map(|value| parse_bound(value, true))
            .transpose()?;
        let filter = hex::encode(Sha256::digest(serde_json::to_vec(&(
            self.family,
            provider.map(Provider::cli_name),
            &self.account,
            kind.map(AlertKind::as_str),
            since,
            until,
        ))?));
        let cursor = if let Some(encoded) = &self.cursor {
            decode_cursor(encoded, &filter, now)?
        } else {
            let until = until.map_or(now, |until| until.min(now));
            // A UTC end date includes that day's final instant, capped at now.
            if self
                .until
                .as_deref()
                .is_some_and(|value| parse_bound(value, false).is_ok_and(|start| start > now))
            {
                return Err(invalid("Alert bounds must not be in the future"));
            }
            let since = since.unwrap_or_else(|| until - Duration::days(7));
            if since > until {
                return Err(invalid("Alert since must not be after until"));
            }
            Cursor {
                version: 1,
                filter,
                as_of: now,
                since,
                until,
                max_id: None,
                before: None,
            }
        };
        Ok(AlertRequest {
            family: self.family,
            provider,
            account: self.account.clone(),
            kind,
            limit: self.limit,
            cursor,
        })
    }
}

fn parse_bound(value: &str, end: bool) -> Result<DateTime<Utc>> {
    if value.len() == 10 {
        let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .map_err(|_| invalid("Alert bounds must be UTC YYYY-MM-DD or RFC 3339 timestamps"))?;
        let date = if end {
            date.succ_opt()
                .ok_or_else(|| invalid("Alert date is out of range"))?
        } else {
            date
        };
        let at = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| invalid("Alert date is out of range"))?
            .and_utc();
        return Ok(if end {
            at - Duration::nanoseconds(1)
        } else {
            at
        });
    }
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| invalid("Alert bounds must be UTC YYYY-MM-DD or RFC 3339 timestamps"))
}

fn decode_cursor(encoded: &str, filter: &str, now: DateTime<Utc>) -> Result<Cursor> {
    if encoded.len() > MAX_CURSOR_BYTES {
        return Err(invalid("Alert cursor is too large"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| invalid("Invalid alert cursor"))?;
    let cursor: Cursor =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid alert cursor"))?;
    if cursor.version != 1 || cursor.filter != filter {
        return Err(invalid("Alert cursor does not match these filters"));
    }
    if cursor.as_of > now
        || cursor.until > cursor.as_of
        || cursor.since > cursor.until
        || cursor.max_id.is_none_or(|id| id <= 0)
        || cursor.before.is_none_or(|(at, id)| {
            at < cursor.since || at > cursor.until || id <= 0 || Some(id) > cursor.max_id
        })
    {
        return Err(invalid("Invalid alert cursor bounds"));
    }
    Ok(cursor)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertPage {
    #[serde(flatten)]
    pub(crate) output: RobotOutput<Vec<AlertRecord>>,
    family: AlertFamily,
    data_source: &'static str,
    live: bool,
    storage_available: bool,
    table_available: bool,
    as_of: DateTime<Utc>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    provider: Option<&'static str>,
    account: Option<String>,
    kind: Option<AlertKind>,
    pagination: Pagination,
    note: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    limit: u16,
    returned: usize,
    has_more: bool,
    next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum AlertRecord {
    Quota(QuotaRecord),
    Budget(RecordedBudgetAlert),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaRecord {
    id: i64,
    detected_at: DateTime<Utc>,
    origin: AlertOrigin,
    #[serde(flatten)]
    alert: QuotaAlert,
}

impl From<RecordedAlert> for AlertRecord {
    fn from(record: RecordedAlert) -> Self {
        Self::Quota(QuotaRecord {
            id: record.id,
            detected_at: record.recorded_at,
            origin: record.origin,
            alert: record.alert,
        })
    }
}

impl AlertRecord {
    const fn position(&self) -> (DateTime<Utc>, i64) {
        match self {
            Self::Quota(record) => (record.detected_at, record.id),
            Self::Budget(record) => (record.detected_at, record.id),
        }
    }
}

/// Database and document failures are redacted before reaching either API.
pub fn read(path: &Path, request: &AlertRequest, runtime: &str) -> Result<AlertPage> {
    read_inner(path, request, runtime).map_err(|_| {
        CautError::Other(anyhow::anyhow!(
            "Alert history is unavailable or contains invalid saved data"
        ))
    })
}

fn read_inner(path: &Path, request: &AlertRequest, runtime: &str) -> Result<AlertPage> {
    let mut cursor = request.cursor.clone();
    let mut storage_available = false;
    let mut table_available = false;
    let mut data = Vec::new();
    if path.try_exists()? {
        storage_available = true;
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(anyhow::Error::from)?;
        connection
            .busy_timeout(StdDuration::from_secs(5))
            .map_err(anyhow::Error::from)?;
        let transaction = connection.transaction().map_err(anyhow::Error::from)?;
        table_available = match request.family {
            AlertFamily::Quota => AlertHistory::new(&transaction).is_available()?,
            AlertFamily::Budget => BudgetHistory::new(&transaction).is_available()?,
        };
        if table_available {
            let max_id = match cursor.max_id {
                Some(id) => id,
                None => transaction
                    .query_row(
                        match request.family {
                            AlertFamily::Quota => {
                                "SELECT COALESCE(MAX(id), 0) FROM quota_alert_events"
                            }
                            AlertFamily::Budget => {
                                "SELECT COALESCE(MAX(id), 0) FROM budget_alert_events"
                            }
                        },
                        [],
                        |row| row.get(0),
                    )
                    .map_err(anyhow::Error::from)?,
            };
            cursor.max_id = Some(max_id);
            data = read_records(&transaction, request, &cursor, max_id)?;
        }
        transaction.commit().map_err(anyhow::Error::from)?;
    }
    if cursor.before.is_some() && !table_available {
        return Err(invalid("Alert cursor history is no longer available"));
    }
    let has_more = data.len() > usize::from(request.limit);
    data.truncate(usize::from(request.limit));
    let next_cursor = if has_more {
        cursor.before = data.last().map(AlertRecord::position);
        Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor)?))
    } else {
        None
    };
    let returned = data.len();
    let mut output = RobotOutput::new("alerts", data);
    runtime.clone_into(&mut output.meta.runtime);
    Ok(AlertPage {
        output,
        family: request.family,
        data_source: "history",
        live: false,
        storage_available,
        table_available,
        as_of: cursor.as_of,
        since: cursor.since,
        until: cursor.until,
        provider: request.provider.map(Provider::cli_name),
        account: request.account.clone(),
        kind: request.kind,
        pagination: Pagination {
            limit: request.limit,
            returned,
            has_more,
            next_cursor,
        },
        note: NOTE,
    })
}

fn read_records(
    connection: &Connection,
    request: &AlertRequest,
    cursor: &Cursor,
    max_id: i64,
) -> Result<Vec<AlertRecord>> {
    match request.family {
        AlertFamily::Quota => {
            // Quota detections are stored at millisecond precision. Round a
            // finer inclusive lower bound up, so an earlier row cannot leak in.
            let mut since = cursor.since;
            let remainder = since.timestamp_subsec_nanos() % 1_000_000;
            if remainder != 0 {
                since += Duration::nanoseconds(i64::from(1_000_000 - remainder));
            }
            if since > cursor.until {
                return Ok(Vec::new());
            }
            let filter = AlertFilter {
                provider: request.provider,
                account: request.account.clone(),
                kind: request.kind,
                since: Some(since),
                until: Some(cursor.until),
                limit: None,
            };
            AlertHistory::new(connection)
                .page(&filter, max_id, cursor.before, request.limit)
                .map(|records| records.into_iter().map(AlertRecord::from).collect())
        }
        AlertFamily::Budget => {
            let filter = BudgetAlertFilter {
                provider: request.provider,
                account: request.account.clone(),
                since: Some(cursor.since),
                until: Some(cursor.until),
                limit: u32::from(request.limit),
            };
            BudgetHistory::new(connection)
                .page(&filter, max_id, cursor.before, request.limit)
                .map(|records| records.into_iter().map(AlertRecord::Budget).collect())
        }
    }
}

fn invalid(message: &str) -> CautError {
    CautError::Config(message.to_owned())
}
