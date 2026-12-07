//! Bounded, read-only history queries shared by HTTP and MCP clients.
//!
//! Detailed pages retain the complete provider observation. Daily pages share
//! the CLI's retention-aware aggregation and never add cumulative cost readings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, NaiveDate, Utc};
use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiBody, json_response};
use crate::core::provider::Provider;
use crate::error::CautError;
use crate::storage::history::{
    DailyHistoryQuery, HistoryAccountIdentity, HistoryObservation, HistoryPageQuery,
};
use crate::storage::{AppPaths, HistoryStore};

const MAX_PAGE_SIZE: u16 = 1000;
const MAX_DAYS: u32 = 3650;
const MAX_QUERY_BYTES: usize = 8192;
// The permit stays with the blocking read even if its HTTP client disconnects.
static HISTORY_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Resolution {
    #[default]
    Snapshots,
    Daily,
}

#[derive(Debug)]
struct HistoryQuery {
    provider: Option<Provider>,
    account: Option<String>,
    days: u32,
    limit: u16,
    resolution: Resolution,
    cursor: Option<Cursor>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Cursor {
    version: u8,
    provider: Option<String>,
    account: Option<String>,
    account_identity: Option<HistoryAccountIdentity>,
    days: u32,
    until: DateTime<Utc>,
    position: Position,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "resolution", rename_all = "lowercase", deny_unknown_fields)]
enum Position {
    Snapshots { at: DateTime<Utc>, id: i64 },
    Daily { provider: String, date: NaiveDate },
}

impl Position {
    const fn resolution(&self) -> Resolution {
        match self {
            Self::Snapshots { .. } => Resolution::Snapshots,
            Self::Daily { .. } => Resolution::Daily,
        }
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn internal(message: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.to_string(),
        }
    }

    fn response(&self) -> Response<ApiBody> {
        let mut response = json_response(self.status, &json!({"error": self.message}));
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(
                hyper::header::RETRY_AFTER,
                hyper::header::HeaderValue::from_static("1"),
            );
        }
        response
    }

    fn into_tool_error(self) -> CautError {
        if self.status == StatusCode::BAD_REQUEST || self.status == StatusCode::CONFLICT {
            CautError::Config(self.message)
        } else {
            CautError::Other(anyhow::anyhow!(self.message))
        }
    }
}

impl HistoryQuery {
    fn parse(provider: Option<&str>, query: Option<&str>) -> Result<Self, ApiError> {
        Self::from_parameters(provider, query_parameters(query.unwrap_or_default())?)
    }

    fn from_parameters(
        provider: Option<&str>,
        mut params: BTreeMap<String, String>,
    ) -> Result<Self, ApiError> {
        if params
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum::<usize>()
            > MAX_QUERY_BYTES
        {
            return Err(ApiError::bad_request("History query is too long"));
        }
        let provider = selected_provider(provider, params.remove("provider").as_deref())?;
        let account = params.remove("account");
        if let Some(account) = &account {
            if provider.is_none() {
                return Err(ApiError::bad_request(
                    "An account filter requires a single provider",
                ));
            }
            if account.trim().is_empty()
                || account.len() > 1024
                || account.chars().any(char::is_control)
            {
                return Err(ApiError::bad_request(
                    "Account must be a nonempty selector of at most 1024 bytes",
                ));
            }
        }
        let days = number_parameter(&mut params, "days", 7, MAX_DAYS)?;
        let limit = u16::try_from(number_parameter(
            &mut params,
            "limit",
            100,
            u32::from(MAX_PAGE_SIZE),
        )?)
        .map_err(ApiError::internal)?;
        let resolution = match params.remove("resolution").as_deref() {
            None | Some("snapshots") => Resolution::Snapshots,
            Some("daily") => Resolution::Daily,
            Some(_) => {
                return Err(ApiError::bad_request(
                    "Resolution must be snapshots or daily",
                ));
            }
        };
        let cursor = params
            .remove("cursor")
            .map(|value| {
                URL_SAFE_NO_PAD
                    .decode(value.as_bytes())
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
                    .ok_or_else(|| ApiError::bad_request("Invalid history cursor"))
            })
            .transpose()?;
        if !params.is_empty() {
            return Err(ApiError::bad_request("Unknown history query parameter"));
        }
        let parsed = Self {
            provider,
            account,
            days,
            limit,
            resolution,
            cursor,
        };
        parsed.validate_cursor()?;
        Ok(parsed)
    }

    fn validate_cursor(&self) -> Result<(), ApiError> {
        let Some(cursor) = &self.cursor else {
            return Ok(());
        };
        let matches = cursor.version == 1
            && cursor.provider.as_deref() == self.provider.map(Provider::cli_name)
            && cursor.account == self.account
            && cursor.account_identity.is_some() == self.account.is_some()
            && cursor.days == self.days
            && cursor.position.resolution() == self.resolution;
        let from = period_start(cursor.until, self.days)?;
        let valid_position = match &cursor.position {
            // SQLite orders RFC 3339 spellings at millisecond precision. A
            // rounded boundary can include an observation within 1 ms of it.
            Position::Snapshots { at, id } => {
                *id > 0
                    && at.signed_duration_since(from) >= chrono::Duration::milliseconds(-1)
                    && at.signed_duration_since(cursor.until) <= chrono::Duration::milliseconds(1)
            }
            Position::Daily { provider, date } => {
                Provider::from_cli_name(provider).is_ok_and(|parsed| {
                    parsed.cli_name() == provider
                        && self.provider.is_none_or(|selected| selected == parsed)
                        && *date >= from.date_naive()
                        && *date <= cursor.until.date_naive()
                })
            }
        };
        if !matches || !valid_position {
            return Err(ApiError::bad_request(
                "History cursor does not match the query",
            ));
        }
        Ok(())
    }

    fn cursor(
        &self,
        until: DateTime<Utc>,
        position: Position,
        account_identity: Option<HistoryAccountIdentity>,
    ) -> Result<String, ApiError> {
        let cursor = Cursor {
            version: 1,
            provider: self
                .provider
                .map(|provider| provider.cli_name().to_string()),
            account: self.account.clone(),
            account_identity,
            days: self.days,
            until,
            position,
        };
        serde_json::to_vec(&cursor)
            .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
            .map_err(ApiError::internal)
    }
}

fn selected_provider(
    path: Option<&str>,
    query: Option<&str>,
) -> Result<Option<Provider>, ApiError> {
    let parse = |value| {
        Provider::from_cli_name(value)
            .map_err(|_| ApiError::bad_request("Unknown history provider"))
    };
    let path = path.map(parse).transpose()?;
    let query = query.map(parse).transpose()?;
    if path.is_some() && query.is_some() && path != query {
        return Err(ApiError::bad_request(
            "Path and query provider filters disagree",
        ));
    }
    Ok(path.or(query))
}

fn number_parameter(
    params: &mut BTreeMap<String, String>,
    name: &str,
    default: u32,
    max: u32,
) -> Result<u32, ApiError> {
    let Some(value) = params.remove(name) else {
        return Ok(default);
    };
    value
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=max).contains(n))
        .ok_or_else(|| ApiError::bad_request(format!("{name} must be between 1 and {max}")))
}

fn query_parameters(query: &str) -> Result<BTreeMap<String, String>, ApiError> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad_request("History query is too long"));
    }
    let mut parameters = BTreeMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| ApiError::bad_request("Query parameters require a value"))?;
        let key = decode_component(key)?;
        let value = decode_component(value)?;
        if parameters.insert(key, value).is_some() {
            return Err(ApiError::bad_request("Duplicate history query parameter"));
        }
    }
    Ok(parameters)
}

/// Form decoding preserves exact account case and rejects invalid UTF-8 or
/// escapes instead of silently changing the requested account identity.
fn decode_component(value: &str) -> Result<String, ApiError> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        bytes.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = input.next().and_then(|byte| char::from(byte).to_digit(16));
                let low = input.next().and_then(|byte| char::from(byte).to_digit(16));
                let (Some(high), Some(low)) = (high, low) else {
                    return Err(ApiError::bad_request("Invalid percent encoding in query"));
                };
                u8::try_from(high * 16 + low).map_err(ApiError::internal)?
            }
            byte => byte,
        });
    }
    String::from_utf8(bytes).map_err(|_| ApiError::bad_request("Query must contain valid UTF-8"))
}

fn period_start(until: DateTime<Utc>, days: u32) -> Result<DateTime<Utc>, ApiError> {
    until
        .date_naive()
        .checked_sub_days(chrono::Days::new(u64::from(days - 1)))
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc())
        .ok_or_else(|| ApiError::bad_request("History period is outside the supported date range"))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HistoryRoute<'a> {
    All,
    Provider(&'a str),
}

pub(super) fn route(path: &str) -> Option<HistoryRoute<'_>> {
    match path {
        "/history" | "/api/v1/history" => Some(HistoryRoute::All),
        path => path
            .strip_prefix("/history/")
            .or_else(|| path.strip_prefix("/api/v1/history/"))
            .map(HistoryRoute::Provider),
    }
}

pub(super) async fn response(route: HistoryRoute<'_>, query: Option<&str>) -> Response<ApiBody> {
    let provider = match route {
        HistoryRoute::All => None,
        HistoryRoute::Provider(provider) => Some(provider),
    };
    let query = match HistoryQuery::parse(provider, query) {
        Ok(query) => query,
        Err(error) => return error.response(),
    };
    let path = AppPaths::new().history_db_file();
    match read_query(path, query).await {
        Ok(output) => json_response(StatusCode::OK, &output),
        Err(error) => error.response(),
    }
}

/// Read the same bounded history report without requiring an HTTP listener.
/// Arguments are already decoded; exact labels and opaque cursors stay intact.
/// The caller owns admission control and must execute this off async workers.
pub(in crate::cli) fn query_saved_history(
    path: PathBuf,
    parameters: BTreeMap<String, String>,
) -> crate::error::Result<Value> {
    let query =
        HistoryQuery::from_parameters(None, parameters).map_err(ApiError::into_tool_error)?;
    read(&path, &query, Utc::now()).map_err(ApiError::into_tool_error)
}

async fn read_query(path: PathBuf, query: HistoryQuery) -> Result<Value, ApiError> {
    let permit = HISTORY_READS.try_acquire().map_err(|_| ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "History reader is busy; retry the query shortly".into(),
    })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read(&path, &query, Utc::now())
    })
    .await
    .map_err(|error| ApiError::internal(format!("History reader failed: {error}")))?
}

fn read(path: &Path, query: &HistoryQuery, now: DateTime<Utc>) -> Result<Value, ApiError> {
    let until = query.cursor.as_ref().map_or(now, |cursor| cursor.until);
    let from = period_start(until, query.days)?;
    let store = HistoryStore::open_read_only(path).map_err(ApiError::internal)?;
    let mut data = Vec::new();
    let mut next = None;
    if let Some(store) = &store {
        let account_identity =
            if let (Some(provider), Some(account)) = (query.provider, query.account.as_deref()) {
                Some(store.history_account_identity(provider, account).map_err(
                    |error| match error {
                        CautError::Config(message) => ApiError::bad_request(message),
                        error => ApiError::internal(error),
                    },
                )?)
            } else {
                None
            };
        // A continuation must not silently follow a reassigned label, a changed
        // legacy organization, or an email newly claimed by a registry account.
        if query
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.account_identity != account_identity)
        {
            return Err(ApiError {
                status: StatusCode::CONFLICT,
                message: "History account selection changed; restart pagination".into(),
            });
        }
        let rows = match query.resolution {
            Resolution::Snapshots => snapshot_rows(store, query, from, until)?,
            Resolution::Daily => daily_rows(store, query, from, until)?,
        };
        let more = rows.len() > usize::from(query.limit);
        let mut last = None;
        for (row, position) in rows.into_iter().take(usize::from(query.limit)) {
            data.push(row);
            last = Some(position);
        }
        if more {
            next = last
                .map(|position| query.cursor(until, position, account_identity))
                .transpose()?;
        }
    }
    Ok(json!({
        "schemaVersion": "caut.v1", "command": "history", "generatedAt": now,
        "errors": [], "meta": {"format": "json", "flags": [], "runtime": "daemon"},
        "dataSource": "history", "live": false, "storageAvailable": store.is_some(),
        "resolution": query.resolution,
        "provider": query.provider.map(Provider::cli_name), "account": query.account,
        "period": {"from": from, "to": until, "days": query.days, "timezone": "UTC"},
        "data": data,
        "pagination": {"limit": query.limit, "hasMore": next.is_some(), "nextCursor": next},
        "note": match query.resolution {
            Resolution::Snapshots => "Retained detailed observations, newest first by observation time (millisecond precision), then snapshot ID. Saved observations are not current provider usage.",
            Resolution::Daily => "Observed UTC daily summaries, ordered by provider then date. Includes compacted history; missing measurements remain null.",
        },
    }))
}

fn snapshot_rows(
    store: &HistoryStore,
    query: &HistoryQuery,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<(Value, Position)>, ApiError> {
    let before = match query.cursor.as_ref().map(|cursor| &cursor.position) {
        Some(Position::Snapshots { at, id }) => Some((*at, *id)),
        _ => None,
    };
    store
        .observation_page(&HistoryPageQuery {
            provider: query.provider,
            account: query.account.as_deref(),
            from,
            to: until,
            before,
            limit: query.limit + 1,
        })
        .map_err(ApiError::internal)
        .map(|rows| rows.into_iter().map(snapshot_row).collect())
}

fn snapshot_row(observation: HistoryObservation) -> (Value, Position) {
    let record = observation.record;
    let position = Position::Snapshots {
        at: record.fetched_at,
        id: record.id,
    };
    let value = json!({
        "snapshotId": record.id, "provider": record.provider.cli_name(),
        "source": record.source, "observedAt": record.fetched_at,
        "accountId": observation.account_id, "accountLabel": observation.account_label,
        "usage": observation.usage.usage, "usageComplete": observation.usage.complete,
        "creditsRemaining": record.credits_remaining,
        "costTodayUsd": record.cost_today_usd, "costMonthToDateUsd": record.cost_mtd_usd,
    });
    (value, position)
}

fn daily_rows(
    store: &HistoryStore,
    query: &HistoryQuery,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<(Value, Position)>, ApiError> {
    let mut providers = query
        .provider
        .map_or_else(|| Provider::ALL.to_vec(), |provider| vec![provider]);
    providers.sort_by_key(|provider| provider.cli_name());
    let last = match query.cursor.as_ref().map(|cursor| &cursor.position) {
        Some(Position::Daily { provider, date }) => Some((provider.as_str(), *date)),
        _ => None,
    };
    let mut rows = Vec::new();
    for provider in providers {
        if last.is_some_and(|(name, _)| provider.cli_name() < name) {
            continue;
        }
        let remaining = usize::from(query.limit) + 1 - rows.len();
        let limit = u32::try_from(remaining).map_err(ApiError::internal)?;
        let days = store
            .daily_history_page(&DailyHistoryQuery {
                provider,
                account: query.account.as_deref(),
                from,
                to: until,
                after: last
                    .filter(|(name, _)| *name == provider.cli_name())
                    .map(|(_, day)| day),
                limit,
            })
            .map_err(ApiError::internal)?;
        rows.extend(days.into_iter().map(|day| {
            let position = Position::Daily {
                provider: provider.cli_name().to_string(),
                date: day.date,
            };
            (
                json!({
                    "provider": provider.cli_name(), "date": day.date,
                    "averagePrimaryUsedPercent": day.average,
                    "maximumPrimaryUsedPercent": day.maximum,
                    "costUsd": day.cost, "hitLimit": day.maximum.map(|used| used >= 100.0),
                }),
                position,
            )
        }));
        if rows.len() > usize::from(query.limit) {
            break;
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{RateWindow, ScopedWindow};
    use crate::storage::{MultiAccountDb, NewUsageSnapshot, SnapshotTrigger};
    use crate::test_utils::make_test_provider_payload;
    use rusqlite::{Connection, params};

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn record(
        path: &Path,
        provider: &str,
        account: &str,
        label: &str,
        at: DateTime<Utc>,
        percent: f64,
    ) -> i64 {
        let store = HistoryStore::open(path).unwrap();
        let mut payload = make_test_provider_payload(provider, "oauth");
        payload.account = Some(label.into());
        payload.usage.updated_at = at;
        payload.usage.primary = Some(RateWindow::new(percent));
        payload.usage.scoped = vec![ScopedWindow {
            label: "Opus".into(),
            kind: Some("weekly".into()),
            severity: None,
            is_active: true,
            window: RateWindow::new(95.0),
        }];
        store
            .record_fetch(&payload, SnapshotTrigger::Periodic, Some(account), None)
            .unwrap()
    }

    fn page(path: &Path, provider: Option<&str>, params: &str) -> Value {
        let value = read(
            path,
            &HistoryQuery::parse(provider, Some(params)).unwrap(),
            now(),
        )
        .unwrap();
        let schema: Value =
            serde_json::from_str(include_str!("../../../schemas/caut-v1.schema.json")).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&value)
            .unwrap_or_else(|error| panic!("history response violates caut.v1: {error}"));
        value
    }

    fn continuation(provider: &str, params: &str, previous: &Value) -> HistoryQuery {
        let cursor = previous["pagination"]["nextCursor"].as_str().unwrap();
        HistoryQuery::parse(Some(provider), Some(&format!("{params}&cursor={cursor}"))).unwrap()
    }

    #[test]
    fn history_query_validates_filters_and_decodes_exact_account_labels() {
        let query = HistoryQuery::parse(
            Some("CLAUDE"),
            Some("account=Work%2FTeam%2BOne+%E2%98%83&days=30&limit=25&resolution=daily"),
        )
        .unwrap();
        assert_eq!(query.provider, Some(Provider::Claude));
        assert_eq!(query.account.as_deref(), Some("Work/Team+One ☃"));
        assert_eq!(query.days, 30);
        assert_eq!(query.limit, 25);
        for invalid in [
            "days=0",
            "days=3651",
            "days=-1",
            "days=abc",
            "limit=0",
            "limit=1001",
            "resolution=weekly",
            "provider=codex",
            "days=2&days=3",
            "%64ays=2&days=3",
            "account=%FF",
            "account=%0",
            "account=%ZZ",
            "account=",
            "account=%0A",
            "unknown=value",
            "days",
            "cursor=garbage",
        ] {
            assert_eq!(
                HistoryQuery::parse(Some("claude"), Some(invalid))
                    .unwrap_err()
                    .status,
                StatusCode::BAD_REQUEST,
                "{invalid}"
            );
        }
        assert!(HistoryQuery::parse(None, Some("account=Work")).is_err());
        assert!(HistoryQuery::parse(Some("made-up"), None).is_err());
        assert_eq!(route("/history"), Some(HistoryRoute::All));
        assert_eq!(
            route("/api/v1/history/codex"),
            Some(HistoryRoute::Provider("codex"))
        );
        assert_eq!(route("/history-missing"), None);
    }

    #[test]
    fn missing_history_is_empty_and_existing_databases_are_not_migrated() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("absent").join("history.sqlite");
        let output = page(&missing, None, "");
        assert_eq!(output["storageAvailable"], false);
        assert_eq!(output["data"], json!([]));
        assert!(!missing.parent().unwrap().exists());

        let path = temp.path().join("old.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep');",
            )
            .unwrap();
        let error = read(&path, &HistoryQuery::parse(None, None).unwrap(), now()).unwrap_err();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        let tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
        let value: String = connection
            .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "keep");
    }

    #[test]
    fn detailed_history_is_account_scoped_complete_and_keyset_paginated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let oldest = record(
            &path,
            "claude",
            "work",
            "Work/Team+One",
            now() - chrono::Duration::hours(2),
            10.0,
        );
        let middle = record(
            &path,
            "claude",
            "work",
            "Work/Team+One",
            now() - chrono::Duration::hours(1),
            20.0,
        );
        let newest = record(
            &path,
            "claude",
            "work",
            "Work/Team+One",
            now() - chrono::Duration::hours(1),
            30.0,
        );
        record(&path, "claude", "personal", "Personal", now(), 90.0);
        record(&path, "codex", "work", "Work/Team+One", now(), 80.0);
        let params = "account=Work%2FTeam%2BOne&limit=2";
        let first = page(&path, Some("claude"), params);
        assert_eq!(first["data"].as_array().unwrap().len(), 2);
        assert_eq!(first["data"][0]["snapshotId"], newest);
        assert_eq!(first["data"][1]["snapshotId"], middle);
        assert_eq!(first["data"][0]["usageComplete"], true);
        assert_eq!(first["data"][0]["usage"]["scoped"][0]["label"], "Opus");
        assert_eq!(first["data"][0]["accountLabel"], "Work/Team+One");
        assert_eq!(first["live"], false);
        let cursor = first["pagination"]["nextCursor"].as_str().unwrap();
        let next = HistoryQuery::parse(Some("claude"), Some(&format!("{params}&cursor={cursor}")))
            .unwrap();
        let second = read(&path, &next, now() + chrono::Duration::days(1)).unwrap();
        assert_eq!(second["period"], first["period"]);
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["data"][0]["snapshotId"], oldest);
        assert_eq!(second["pagination"]["hasMore"], false);
        assert!(
            HistoryQuery::parse(Some("codex"), Some(&format!("{params}&cursor={cursor}"))).is_err()
        );
        assert!(
            HistoryQuery::parse(
                Some("claude"),
                Some(&format!("{params}&days=30&cursor={cursor}"))
            )
            .is_err()
        );
        assert_eq!(
            page(&path, Some("claude"), "account=work%2FTeam%2BOne")["data"],
            json!([])
        );
        let id = first["data"][0]["accountId"].as_str().unwrap();
        assert_eq!(
            page(&path, Some("claude"), &format!("account={id}"))["data"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn bounded_pages_do_not_decode_unrequested_history() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let older = record(
            &path,
            "claude",
            "work",
            "Work",
            now() - chrono::Duration::days(1),
            5.0,
        );
        record(
            &path,
            "claude",
            "work",
            "Work",
            now() - chrono::Duration::hours(1),
            15.0,
        );
        let newest = record(&path, "claude", "work", "Work", now(), 30.0);
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE usage_snapshots SET usage_json='invalid old document' WHERE id=?1",
                [older],
            )
            .unwrap();
        let output = page(&path, Some("claude"), "account=Work&limit=1");
        assert_eq!(output["data"][0]["snapshotId"], newest);
        assert_eq!(output["pagination"]["hasMore"], true);
        assert!(
            read(
                &path,
                &HistoryQuery::parse(Some("claude"), Some("account=Work&limit=3")).unwrap(),
                now()
            )
            .is_err()
        );
    }

    #[test]
    fn snapshot_pages_normalize_legacy_timestamps_and_preserve_submillisecond_ties() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        HistoryStore::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        for timestamp in [
            "2026-11-30T11:00:00Z",
            "2026-11-30T06:00:00-05:00",
            "2026-11-30T13:00:00+02:00",
            "2026-11-30T11:00:00.0001+00:00",
            "2026-11-30T11:00:00.0002Z",
            "2026-11-30T12:00:00+02:00",
            "2026-11-29T23:30:00-12:00",
            // Outside the requested UTC day despite the matching textual date.
            "2026-11-30T00:30:00+02:00",
            // After the report's UTC end despite its earlier textual hour.
            "2026-11-30T06:00:00-07:00",
        ] {
            conn.execute(
                "INSERT INTO usage_snapshots(provider,source,fetched_at,primary_used_pct)
                 VALUES ('claude','oauth',?1,10)",
                [timestamp],
            )
            .unwrap();
        }
        let params = "days=1&limit=1";
        let mut query = HistoryQuery::parse(Some("claude"), Some(params)).unwrap();
        let mut seen = Vec::new();
        for _ in 0..10 {
            let output = read(&path, &query, now()).unwrap();
            let rows = output["data"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            let id = rows[0]["snapshotId"].as_i64().unwrap();
            assert!(
                !seen.contains(&id),
                "A timestamp spelling caused a repeated page"
            );
            seen.push(id);
            if output["pagination"]["hasMore"] == false {
                break;
            }
            query = continuation("claude", params, &output);
        }
        assert_eq!(seen, [7, 5, 4, 3, 2, 1, 6]);
    }

    #[test]
    fn page_cursors_reject_reassigned_labels_but_preserve_registry_id_selection() {
        for resolution in ["snapshots", "daily"] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("history.sqlite");
            for days in [1, 2] {
                let at = now() - chrono::Duration::days(days);
                record(&path, "claude", "work", "Work", at, 10.0);
                record(&path, "claude", "other", "Other", at, 90.0);
            }
            let conn = Connection::open(&path).unwrap();
            let id: String = conn
                .query_row(
                    "SELECT id FROM accounts WHERE provider='claude' AND email='token:work'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let params = format!("account=Work&limit=1&resolution={resolution}");
            let first = page(&path, Some("claude"), &params);
            let next = continuation("claude", &params, &first);
            let id_params = format!("account={id}&limit=1&resolution={resolution}");
            let by_id = page(&path, Some("claude"), &id_params);
            let next_by_id = continuation("claude", &id_params, &by_id);
            conn.execute_batch(
                "UPDATE accounts SET label='Renamed' WHERE email='token:work';
                 UPDATE accounts SET label='Work' WHERE email='token:other';",
            )
            .unwrap();
            let error = read(&path, &next, now()).unwrap_err();
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert!(error.message.contains("restart pagination"));
            assert_eq!(
                read(&path, &next_by_id, now()).unwrap()["data"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            // A fresh query still follows the exact selector's current meaning.
            let reassigned = page(&path, Some("claude"), &params);
            let used = if resolution == "snapshots" {
                &reassigned["data"][0]["usage"]["primary"]["usedPercent"]
            } else {
                &reassigned["data"][0]["averagePrimaryUsedPercent"]
            };
            assert_eq!(*used, json!(90.0));
        }
    }

    #[test]
    fn legacy_cursor_rejects_changed_organization_or_new_registry_identity() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        HistoryStore::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        for minutes in [1, 2] {
            let legacy = NewUsageSnapshot {
                fetched_at: now() - chrono::Duration::minutes(minutes),
                account_email: Some("legacy@example.com".into()),
                account_org: Some("Team A".into()),
                primary_used_pct: Some(10.0),
                ..NewUsageSnapshot::new("claude")
            };
            MultiAccountDb::new(&conn).insert_snapshot(&legacy).unwrap();
        }
        let params = "account=legacy%40example.com&limit=1";
        let first = page(&path, Some("claude"), params);
        let next = continuation("claude", params, &first);
        conn.execute("UPDATE usage_snapshots SET account_org='Team B'", [])
            .unwrap();
        assert_eq!(
            read(&path, &next, now()).unwrap_err().status,
            StatusCode::CONFLICT
        );
        conn.execute("UPDATE usage_snapshots SET account_org='Team A'", [])
            .unwrap();
        MultiAccountDb::new(&conn)
            .insert_account(&crate::storage::Account::new(
                "claude",
                "legacy@example.com",
            ))
            .unwrap();
        assert_eq!(
            read(&path, &next, now()).unwrap_err().status,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn history_rejects_ambiguous_accounts_and_marks_legacy_documents_partial() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        record(&path, "claude", "a", "Shared", now(), 10.0);
        record(&path, "claude", "b", "Shared", now(), 20.0);
        let error = read(
            &path,
            &HistoryQuery::parse(Some("claude"), Some("account=Shared")).unwrap(),
            now(),
        )
        .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert!(error.message.contains("ambiguous"));
        let conn = Connection::open(&path).unwrap();
        let legacy = NewUsageSnapshot {
            fetched_at: now(),
            primary_used_pct: Some(12.0),
            ..NewUsageSnapshot::new("codex")
        };
        MultiAccountDb::new(&conn).insert_snapshot(&legacy).unwrap();
        let output = page(&path, Some("codex"), "");
        assert_eq!(output["data"][0]["usageComplete"], false);
        assert_eq!(output["data"][0]["usage"]["primary"]["usedPercent"], 12.0);
    }

    #[test]
    fn daily_history_combines_retention_tiers_without_mixing_accounts_or_summing_counters() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let work = record(&path, "claude", "work", "Work", now(), 60.0);
        let personal = record(&path, "claude", "personal", "Personal", now(), 90.0);
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE usage_snapshots SET cost_today_usd=6 WHERE id=?1",
            [work],
        )
        .unwrap();
        conn.execute(
            "UPDATE usage_snapshots SET cost_today_usd=9 WHERE id=?1",
            [personal],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO daily_aggregates(provider, date, account_id, primary_avg_used_pct,
             primary_max_used_pct, primary_samples, sample_count, total_cost_usd)
             SELECT provider, '2026-11-30', account_id, 20, 30, 3, 3, 4
             FROM usage_snapshots WHERE id=?1",
            [work],
        )
        .unwrap();
        let output = page(&path, Some("claude"), "account=Work&resolution=daily");
        assert_eq!(output["data"].as_array().unwrap().len(), 1);
        assert_eq!(output["data"][0]["averagePrimaryUsedPercent"], 30.0);
        assert_eq!(output["data"][0]["maximumPrimaryUsedPercent"], 60.0);
        assert_eq!(output["data"][0]["costUsd"], 6.0);
        let all = page(&path, Some("claude"), "resolution=daily");
        assert_eq!(all["data"][0]["costUsd"], 15.0);
        assert_eq!(all["data"][0]["averagePrimaryUsedPercent"], 42.0);
        assert_eq!(
            page(&path, Some("claude"), "resolution=daily&account=Missing")["data"],
            json!([])
        );
    }

    #[test]
    fn daily_pages_cross_provider_boundaries_and_keep_unknown_measurements_null() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        HistoryStore::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        for (provider, date) in [
            ("claude", "2026-11-28"),
            ("claude", "2026-11-29"),
            ("codex", "2026-11-28"),
        ] {
            conn.execute(
                "INSERT INTO daily_aggregates(provider,date,sample_count) VALUES (?1,?2,1)",
                params![provider, date],
            )
            .unwrap();
        }
        let first = page(&path, None, "resolution=daily&limit=2");
        assert_eq!(first["data"][0]["provider"], "claude");
        assert_eq!(first["data"][1]["date"], "2026-11-29");
        assert_eq!(first["data"][0]["averagePrimaryUsedPercent"], Value::Null);
        assert_eq!(first["data"][0]["hitLimit"], Value::Null);
        let cursor = first["pagination"]["nextCursor"].as_str().unwrap();
        let second = page(
            &path,
            None,
            &format!("resolution=daily&limit=2&cursor={cursor}"),
        );
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["data"][0]["provider"], "codex");
        assert_eq!(second["pagination"]["hasMore"], false);
    }

    #[test]
    fn compacted_legacy_accounts_with_multiple_organizations_remain_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        HistoryStore::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        for organization in ["Team A", "Team B"] {
            conn.execute(
                "INSERT INTO daily_aggregates(provider,date,account_email,account_org,sample_count)
                 VALUES ('codex','2026-11-29','shared@example.com',?1,1)",
                [organization],
            )
            .unwrap();
        }
        let error = read(
            &path,
            &HistoryQuery::parse(
                Some("codex"),
                Some("account=shared%40example.com&resolution=daily"),
            )
            .unwrap(),
            now(),
        )
        .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert!(error.message.contains("multiple organizations"));
    }
}
