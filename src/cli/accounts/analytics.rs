//! Read-only fleet analytics from comparable observations and durable switch outcomes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use clap::{Args, ValueEnum};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

use super::{display_identity, display_text};
use crate::cli::args::OutputFormat;
use crate::core::models::{RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;
use crate::storage::multi_account::decode_usage_document;
use crate::storage::{Account, AppPaths, MultiAccountDb};

const MAX_ACCOUNTS: usize = 200;
const MAX_ACCOUNT_ROWS: u32 = 10_000;
const MAX_TOTAL_ROWS: u32 = 100_000;
const MAX_SWITCH_EVENTS: usize = 9_999;
const NOTE: &str = "Consumption is the sum of observed percentage-point increases in comparable \
    intervals, not tokens, spending or hours active. Samples are not time-weighted. Missing and \
    compacted observations cannot prove inactivity or complete consumption. Recommendations use \
    fresh saved observations only: verify live quotas and credentials before switching. No \
    provider requests, credential changes or history writes are performed.";

#[derive(Debug, Args)]
pub struct AnalyticsArgs {
    /// Restrict the observed account registry to one provider
    #[arg(long, short)]
    pub(super) provider: Option<String>,
    /// Exact registry ID, email or label; ambiguous selectors are rejected
    #[arg(long)]
    pub(super) account: Option<String>,
    /// Analyze this many days before --until (or now)
    #[arg(long, default_value = "30", conflicts_with = "since", value_parser = clap::value_parser!(u32).range(1..=3650))]
    days: u32,
    /// Inclusive start as RFC 3339 or a UTC YYYY-MM-DD date
    #[arg(long)]
    since: Option<String>,
    /// Exclusive end as RFC 3339 or a UTC date (includes that whole date)
    #[arg(long)]
    until: Option<String>,
    /// Select one stable quota slot
    #[arg(long, value_enum, default_value = "primary", conflicts_with = "scope")]
    window: Window,
    /// Select this exact named model quota instead of a numbered slot
    #[arg(long, value_name = "LABEL")]
    scope: Option<String>,
    /// Never infer consumption across longer observation gaps
    #[arg(long, default_value = "60", value_parser = clap::value_parser!(u32).range(1..=1440))]
    max_gap_minutes: u32,
    /// Mark accounts not observed for this many days as observation-dormant
    #[arg(long, default_value = "7", value_parser = clap::value_parser!(u32).range(1..=3650))]
    dormant_days: u32,
    /// Minimum headroom in every observed quota for a recommendation
    #[arg(long, default_value = "20", value_name = "PERCENT")]
    min_remaining: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Window {
    Primary,
    Secondary,
    Tertiary,
}

impl Window {
    const fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Tertiary => "tertiary",
        }
    }

    const fn select(self, usage: &UsageSnapshot) -> Option<&RateWindow> {
        match self {
            Self::Primary => usage.primary.as_ref(),
            Self::Secondary => usage.secondary.as_ref(),
            Self::Tertiary => usage.tertiary.as_ref(),
        }
    }
}

impl AnalyticsArgs {
    fn bounds(&self, now: DateTime<Utc>) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        if !self.min_remaining.is_finite() || !(0.0..=100.0).contains(&self.min_remaining) {
            return Err(CautError::Config(
                "--min-remaining must be between 0 and 100".into(),
            ));
        }
        for (name, value) in [("Scope", &self.scope), ("Account selector", &self.account)] {
            if value
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                return Err(CautError::Config(format!("{name} cannot be empty")));
            }
        }
        let requested_until = self
            .until
            .as_deref()
            .map(|value| boundary(value, true))
            .transpose()?
            .unwrap_or(now);
        if requested_until > now + Duration::days(1) {
            return Err(CautError::Config(
                "Analytics end cannot be more than one day in the future".into(),
            ));
        }
        let until = requested_until.min(now);
        let since = self
            .since
            .as_deref()
            .map(|value| boundary(value, false))
            .transpose()?
            .unwrap_or_else(|| until - Duration::days(i64::from(self.days)));
        if since >= until {
            return Err(CautError::Config(
                "Analytics start must precede its end and must not be in the future".into(),
            ));
        }
        Ok((since, until))
    }

    fn unsupported(&self, provider: &str) -> Option<&'static str> {
        if Provider::from_cli_name(provider).is_err() {
            Some("The provider is not recognized by this version of caut")
        } else if provider == "vertexai" {
            Some("Allocation and rate gauges do not measure cumulative consumption")
        } else if self.scope.is_some() {
            None
        } else if matches!(provider, "gemini" | "copilot" | "minimax") {
            Some("The summary can change quota identity; select an exact --scope label")
        } else if (self.window == Window::Secondary
            && !matches!(
                provider,
                "claude" | "codex" | "factory" | "opencode" | "kimi" | "zai"
            ))
            || (self.window == Window::Tertiary
                && !matches!(provider, "factory" | "opencode" | "zai"))
        {
            Some("This provider has no stable cumulative quota in this slot")
        } else {
            None
        }
    }
}

fn boundary(value: &str, end: bool) -> Result<DateTime<Utc>> {
    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        return Ok(at.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        CautError::Config("Use an RFC 3339 timestamp or UTC YYYY-MM-DD date".into())
    })?;
    let date = if end {
        date.succ_opt()
            .ok_or_else(|| CautError::Config("Analytics date is out of range".into()))?
    } else {
        date
    };
    date.and_hms_opt(0, 0, 0)
        .map(|at| at.and_utc())
        .ok_or_else(|| CautError::Config("Analytics date is out of range".into()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    schema_version: &'static str,
    command: &'static str,
    generated_at: DateTime<Utc>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    window: Option<Window>,
    scope: Option<String>,
    accounts_truncated: bool,
    max_accounts: usize,
    max_observations_per_account: u32,
    max_total_observations: u32,
    accounts: Vec<AccountAnalysis>,
    switches: SwitchSummary,
    recommendations: Vec<Recommendation>,
    note: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountAnalysis {
    account_id: String,
    provider: String,
    label: Option<String>,
    email: Option<String>,
    tracked: bool,
    observation_status: &'static str,
    last_observed_at: Option<DateTime<Utc>>,
    observations: u32,
    duplicate_observations: u32,
    unavailable_observations: u32,
    observations_truncated: bool,
    reason: Option<&'static str>,
    latest: Option<Latest>,
    cohorts: Vec<Cohort>,
    switches: AccountSwitches,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Latest {
    observed_at: DateTime<Utc>,
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    used_percent: Option<f64>,
    resets_at: Option<DateTime<Utc>>,
    usage_complete: bool,
    freshness: &'static str,
    recommendation_reason: &'static str,
    tightest_remaining_percent: Option<f64>,
}

type CohortKey = (String, Option<String>, Option<i32>);

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cohort {
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    samples: u32,
    sample_mean_used_percent: f64,
    max_used_percent: f64,
    observed_consumption_points: f64,
    observed_interval_seconds: u32,
    comparable_intervals: u32,
    skipped_intervals: u32,
    #[serde(skip)]
    previous: Option<(DateTime<Utc>, RateWindow)>,
}

impl Cohort {
    fn observe(
        &mut self,
        at: DateTime<Utc>,
        window: RateWindow,
        max_gap_minutes: u32,
    ) -> Result<()> {
        self.samples += 1;
        self.sample_mean_used_percent +=
            (window.used_percent - self.sample_mean_used_percent) / f64::from(self.samples);
        self.max_used_percent = self.max_used_percent.max(window.used_percent);
        if let Some((previous_at, previous)) = &self.previous {
            let seconds = (at - *previous_at).num_seconds();
            let comparable = seconds > 0
                && seconds <= i64::from(max_gap_minutes) * 60
                && window.used_percent >= previous.used_percent
                && window.resets_at == previous.resets_at
                && previous.resets_at.is_none_or(|reset| reset > at);
            if comparable {
                self.observed_consumption_points += window.used_percent - previous.used_percent;
                if !self.observed_consumption_points.is_finite() {
                    return Err(CautError::Config(
                        "Observed quota consumption exceeds the supported numeric range".into(),
                    ));
                }
                self.observed_interval_seconds += u32::try_from(seconds).expect("bounded interval");
                self.comparable_intervals += 1;
            } else {
                self.skipped_intervals += 1;
            }
        }
        self.previous = Some((at, window));
        Ok(())
    }
}

#[derive(Default, Serialize)]
struct Counts {
    succeeded: u32,
    failed: u32,
    pending: u32,
}

impl Counts {
    fn record(&mut self, status: &str) {
        match status {
            "succeeded" => self.succeeded += 1,
            "failed" => self.failed += 1,
            "pending" => self.pending += 1,
            _ => {}
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountSwitches {
    native_login_in: Counts,
    native_login_out: Counts,
    caut_default_in: Counts,
    caut_default_out: Counts,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchSummary {
    native_login: Counts,
    caut_default: Counts,
    unattributed_events: u32,
    events_truncated: bool,
    max_events_per_namespace: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Recommendation {
    provider: String,
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    account_id: String,
    label: Option<String>,
    observed_at: DateTime<Utc>,
    tightest_remaining_percent: f64,
    requires_live_validation: bool,
}

struct Reading {
    at: DateTime<Utc>,
    source: String,
    window: Option<RateWindow>,
    document: Option<String>,
}

type SelectedMeter = Option<(Option<String>, RateWindow)>;

impl Reading {
    fn meter(&self, args: &AnalyticsArgs) -> Result<(Option<UsageSnapshot>, SelectedMeter)> {
        let usage = self
            .document
            .as_deref()
            .map(|document| decode_usage_document(document, self.at))
            .transpose()?;
        let selected = if let Some(scope) = &args.scope {
            let mut matching = usage
                .as_ref()
                .into_iter()
                .flat_map(|usage| &usage.scoped)
                .filter(|window| window.label == *scope);
            let selected = matching
                .next()
                .map(|scope| (scope.kind.clone(), scope.window.clone()));
            if matching.next().is_some() {
                return Err(CautError::Config(
                    "The selected scope label identifies multiple quotas; its history is ambiguous"
                        .into(),
                ));
            }
            selected
        } else {
            usage
                .as_ref()
                .and_then(|usage| args.window.select(usage))
                .cloned()
                .or_else(|| usage.is_none().then(|| self.window.clone()).flatten())
                .map(|window| (None, window))
        };
        Ok((usage, selected))
    }
}

fn db_error(error: rusqlite::Error) -> CautError {
    CautError::Other(anyhow::Error::new(error).context("read account analytics"))
}

fn read_row(row: &rusqlite::Row<'_>) -> Result<Reading> {
    let at = boundary(&row.get::<_, String>(0).map_err(db_error)?, false)?;
    let used: Option<f64> = row.get(2).map_err(db_error)?;
    let reset: Option<String> = row.get(4).map_err(db_error)?;
    Ok(Reading {
        at,
        source: row.get(1).map_err(db_error)?,
        window: used
            .map(|used_percent| -> Result<RateWindow> {
                Ok(RateWindow {
                    used_percent,
                    window_minutes: row.get(3).map_err(db_error)?,
                    resets_at: reset
                        .as_deref()
                        .map(|value| boundary(value, false))
                        .transpose()?,
                    reset_description: None,
                })
            })
            .transpose()?,
        document: row.get(5).map_err(db_error)?,
    })
}

fn valid_meter(window: &RateWindow, at: DateTime<Utc>) -> bool {
    window.used_percent.is_finite()
        && window.used_percent >= 0.0
        && window.window_minutes.is_none_or(|minutes| minutes > 0)
        && window.resets_at.is_none_or(|reset| reset > at)
}

fn latest(
    reading: &Reading,
    args: &AnalyticsArgs,
    now: DateTime<Utc>,
    supported: bool,
    tracked: bool,
) -> Result<Latest> {
    let (usage, selected) = reading.meter(args)?;
    let freshness = if reading.at > now {
        "future"
    } else if (now - reading.at)
        .to_std()
        .is_ok_and(|age| age <= StdDuration::from_secs(DEFAULT_OFFLINE_TTL_SECS))
    {
        "fresh"
    } else {
        "stale"
    };
    let (kind, window) = selected.map_or((None, None), |(kind, window)| (kind, Some(window)));
    let reason = if !supported {
        "unsupportedQuota"
    } else if !tracked {
        "accountDeactivated"
    } else if freshness != "fresh" {
        freshness
    } else if usage.is_none() {
        "incompleteLegacyObservation"
    } else if window
        .as_ref()
        .is_none_or(|window| !valid_meter(window, now))
    {
        "missingOrExpiredQuota"
    } else if usage
        .as_ref()
        .is_some_and(|usage| usage.ordinary_usage_allowed == Some(false))
    {
        "ordinaryUsageBlocked"
    } else {
        "eligible"
    };
    let headroom = usage
        .as_ref()
        .filter(|_| reason == "eligible")
        .and_then(|usage| {
            let mut windows = [
                usage.primary.as_ref(),
                usage.secondary.as_ref(),
                usage.tertiary.as_ref(),
            ]
            .into_iter()
            .flatten()
            .chain(usage.scoped.iter().map(|scope| &scope.window));
            if windows.any(|window| !valid_meter(window, now)) {
                return None;
            }
            if usage.provider_cost.as_ref().is_some_and(|cost| {
                cost.limit < 0.0
                    || cost.used < 0.0
                    || (cost.limit > 0.0
                        && (!(now - cost.updated_at).to_std().is_ok_and(|age| {
                            age <= StdDuration::from_secs(DEFAULT_OFFLINE_TTL_SECS)
                        }) || cost.resets_at.is_some_and(|reset| reset <= now)))
            }) {
                return None;
            }
            usage
                .worst_used_percent()
                .filter(|used| used.is_finite() && *used >= 0.0)
                .map(|used| (100.0 - used).max(0.0))
        });
    let reason = if reason == "eligible" {
        match headroom {
            None => "unverifiedOtherQuota",
            Some(value) if value <= 0.0 || value < args.min_remaining => "insufficientHeadroom",
            Some(_) => "eligible",
        }
    } else {
        reason
    };
    Ok(Latest {
        observed_at: reading.at,
        source: reading.source.clone(),
        kind,
        window_minutes: window.as_ref().and_then(|window| window.window_minutes),
        used_percent: window.as_ref().map(|window| window.used_percent),
        resets_at: window.and_then(|window| window.resets_at),
        usage_complete: usage.is_some(),
        freshness,
        recommendation_reason: reason,
        tightest_remaining_percent: headroom,
    })
}

fn analyze(
    connection: &Connection,
    account: &Account,
    args: &AnalyticsArgs,
    report: &Report,
    remaining: &mut u32,
    documented: bool,
) -> Result<AccountAnalysis> {
    let slot = args.window.name();
    let document = if documented { "usage_json" } else { "NULL" };
    let fields = format!(
        "fetched_at,source,{slot}_used_pct,{slot}_window_minutes,{slot}_resets_at,{document}"
    );
    let mut latest_query = connection.prepare(&format!("SELECT {fields} FROM usage_snapshots WHERE account_id=?1 AND provider=?2 ORDER BY julianday(fetched_at) DESC,id DESC LIMIT 1")).map_err(db_error)?;
    let mut rows = latest_query
        .query(params![account.id, account.provider])
        .map_err(db_error)?;
    let last = rows.next().map_err(db_error)?.map(read_row).transpose()?;
    let last_observed_at = last.as_ref().map(|reading| reading.at);
    let reason = args.unsupported(&account.provider);
    let mut result = AccountAnalysis {
        account_id: account.id.clone(),
        provider: account.provider.clone(),
        label: account.label.clone(),
        email: display_identity(account, None).0,
        tracked: account.is_active,
        observation_status: "underObserved",
        last_observed_at,
        observations: 0,
        duplicate_observations: 0,
        unavailable_observations: 0,
        observations_truncated: false,
        reason,
        latest: last
            .as_ref()
            .map(|reading| {
                latest(
                    reading,
                    args,
                    report.generated_at,
                    reason.is_none(),
                    account.is_active,
                )
            })
            .transpose()?,
        cohorts: Vec::new(),
        switches: AccountSwitches::default(),
    };
    let readings = load_readings(connection, account, report, &fields, remaining, &mut result)?;
    let mut cohorts = BTreeMap::<CohortKey, Cohort>::new();
    for reading in readings {
        result.observations += 1;
        let (_, selected) = reading.meter(args)?;
        let selected =
            selected.filter(|(_, window)| reason.is_none() && valid_meter(window, reading.at));
        let key = selected
            .as_ref()
            .map(|(kind, window)| (reading.source.clone(), kind.clone(), window.window_minutes));
        for (existing, cohort) in &mut cohorts {
            if existing.0 == reading.source && Some(existing) != key.as_ref() {
                cohort.previous = None;
            }
        }
        if let (Some(key), Some((_, window))) = (key, selected) {
            let cohort = cohorts.entry(key.clone()).or_insert_with(|| Cohort {
                source: key.0,
                kind: key.1,
                window_minutes: key.2,
                ..Cohort::default()
            });
            cohort.observe(reading.at, window, args.max_gap_minutes)?;
        } else {
            result.unavailable_observations += 1;
        }
    }
    result.cohorts = cohorts.into_values().collect();
    result.observation_status = observation_status(&result, args, report.generated_at);
    Ok(result)
}

fn load_readings(
    connection: &Connection,
    account: &Account,
    report: &Report,
    fields: &str,
    remaining: &mut u32,
    result: &mut AccountAnalysis,
) -> Result<Vec<Reading>> {
    let limit = (*remaining).min(MAX_ACCOUNT_ROWS);
    let mut statement = connection.prepare(&format!("SELECT {fields} FROM usage_snapshots WHERE account_id=?1 AND provider=?2 AND (julianday(fetched_at) IS NULL OR (julianday(fetched_at)>=julianday(?3) AND julianday(fetched_at)<=julianday(?4))) ORDER BY julianday(fetched_at) DESC,id DESC LIMIT ?5")).map_err(db_error)?;
    let mut rows = statement
        .query(params![
            account.id,
            account.provider,
            report.since.to_rfc3339(),
            report.until.to_rfc3339(),
            limit + 1
        ])
        .map_err(db_error)?;
    let mut readings = BTreeMap::new();
    let mut scanned = 0;
    while let Some(row) = rows.next().map_err(db_error)? {
        if scanned == limit {
            result.observations_truncated = true;
            break;
        }
        scanned += 1;
        let reading = read_row(row)?;
        if reading.at < report.since || reading.at >= report.until {
            continue;
        }
        match readings.entry((reading.at, reading.source.clone())) {
            std::collections::btree_map::Entry::Occupied(_) => result.duplicate_observations += 1,
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(reading);
            }
        }
    }
    *remaining -= scanned;
    Ok(readings.into_values().collect())
}

fn observation_status(
    result: &AccountAnalysis,
    args: &AnalyticsArgs,
    now: DateTime<Utc>,
) -> &'static str {
    match result.last_observed_at {
        None => "neverObserved",
        Some(at) if at > now => "futureObservation",
        Some(at) if now - at >= Duration::days(i64::from(args.dormant_days)) => {
            "observationDormant"
        }
        _ if result.observations == 0 => "notObservedInPeriod",
        _ if result
            .cohorts
            .iter()
            .all(|cohort| cohort.comparable_intervals == 0) =>
        {
            "underObserved"
        }
        _ => "observed",
    }
}

type TokenIdentities = BTreeMap<(String, String), Option<String>>;

fn token_identities(connection: &Connection, accounts: &[Account]) -> Result<TokenIdentities> {
    let mut tokens = BTreeMap::new();
    for account in accounts {
        let token = account
            .metadata
            .as_deref()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
            .and_then(|value| {
                value
                    .get("tokenAccountId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });
        if let Some(token) = token
            .filter(|token| !token.trim().is_empty() && account.email == format!("token:{token}"))
        {
            let matches: i64 = connection.query_row("SELECT COUNT(*) FROM accounts WHERE provider=?1 AND email=?2 AND CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.tokenAccountId') END = ?3", params![account.provider, account.email, token], |row| row.get(0)).map_err(db_error)?;
            tokens.insert(
                (account.provider.clone(), token),
                (matches == 1).then(|| account.id.clone()),
            );
        }
    }
    Ok(tokens)
}

fn switch_counts(
    connection: &Connection,
    accounts: &[Account],
    report: &mut Report,
    provider: Option<Provider>,
    filtered_account: bool,
) -> Result<()> {
    let tokens = token_identities(connection, accounts)?;
    let registry: BTreeSet<_> = accounts
        .iter()
        .map(|account| (account.provider.clone(), account.id.clone()))
        .collect();
    let provider = provider.map(Provider::cli_name).or_else(|| {
        filtered_account
            .then(|| accounts.first().map(|account| account.provider.as_str()))
            .flatten()
    });
    for native in [false, true] {
        let table = if native {
            "switch_log"
        } else {
            "token_account_switch_log"
        };
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !exists {
            continue;
        }
        let selected = if filtered_account {
            if native {
                accounts.first().map(|account| account.id.clone())
            } else {
                tokens
                    .iter()
                    .find_map(|((_, token), account)| account.as_ref().map(|_| token.clone()))
            }
        } else {
            None
        };
        if filtered_account && selected.is_none() {
            continue;
        }
        let status = if native {
            "CASE WHEN success != 0 THEN 'succeeded' ELSE 'failed' END"
        } else {
            "status"
        };
        let sql = format!(
            "SELECT timestamp,provider,from_account_id,to_account_id,{status} FROM {table} WHERE (?1 IS NULL OR provider=?1) AND julianday(timestamp)>=julianday(?2) AND julianday(timestamp)<=julianday(?3) AND (?4 IS NULL OR from_account_id=?4 OR to_account_id=?4) ORDER BY julianday(timestamp) DESC,id DESC LIMIT 10000"
        );
        let mut statement = connection.prepare(&sql).map_err(db_error)?;
        let mut rows = statement
            .query(params![
                provider,
                report.since.to_rfc3339(),
                report.until.to_rfc3339(),
                selected
            ])
            .map_err(db_error)?;
        let mut scanned = 0;
        while let Some(row) = rows.next().map_err(db_error)? {
            if scanned == MAX_SWITCH_EVENTS {
                report.switches.events_truncated = true;
                break;
            }
            scanned += 1;
            let at = boundary(&row.get::<_, String>(0).map_err(db_error)?, false)?;
            if at < report.since || at >= report.until {
                continue;
            }
            let provider: String = row.get(1).map_err(db_error)?;
            let from_id: Option<String> = row.get(2).map_err(db_error)?;
            let to_id: Option<String> = row.get(3).map_err(db_error)?;
            let status: String = row.get(4).map_err(db_error)?;
            if !matches!(status.as_str(), "succeeded" | "failed" | "pending") {
                return Err(CautError::Config("Unsupported saved switch status".into()));
            }
            let resolve = |id: &str| {
                let key = (provider.clone(), id.to_string());
                if native {
                    registry.contains(&key).then(|| id.to_string())
                } else {
                    tokens.get(&key).and_then(Clone::clone)
                }
            };
            let from = from_id.as_deref().and_then(resolve);
            let to = to_id.as_deref().and_then(resolve);
            if from.is_none() && to.is_none() {
                report.switches.unattributed_events += 1;
            }
            record_switch(report, from.as_deref(), to.as_deref(), &status, native);
        }
    }
    Ok(())
}

fn record_switch(
    report: &mut Report,
    from: Option<&str>,
    to: Option<&str>,
    status: &str,
    native: bool,
) {
    let counts = if native {
        &mut report.switches.native_login
    } else {
        &mut report.switches.caut_default
    };
    counts.record(status);
    for account in &mut report.accounts {
        let activity = &mut account.switches;
        if from == Some(account.account_id.as_str()) {
            if native {
                &mut activity.native_login_out
            } else {
                &mut activity.caut_default_out
            }
            .record(status);
        }
        if to == Some(account.account_id.as_str()) {
            if native {
                &mut activity.native_login_in
            } else {
                &mut activity.caut_default_in
            }
            .record(status);
        }
    }
}

fn accounts(
    connection: &Connection,
    args: &AnalyticsArgs,
    provider: Option<Provider>,
) -> Result<(Vec<Account>, bool)> {
    let db = MultiAccountDb::new(connection);
    if let Some(selector) = args.account.as_deref().map(str::trim)
        && let Some(account) = db.get_account(selector)?.filter(|account| {
            provider.is_none_or(|provider| account.provider == provider.cli_name())
        })
    {
        return Ok((vec![account], false));
    }
    // Bound materialized registry data too. Selector filtering happens before
    // its two-row ambiguity limit, so an account beyond the fleet cap is selectable.
    let sql = if args.account.is_some() {
        "SELECT id FROM accounts AS a WHERE (?1 IS NULL OR provider=?1) AND (label=?2 OR COALESCE((SELECT account_email FROM usage_snapshots WHERE account_id=a.id AND provider=a.provider ORDER BY julianday(fetched_at) DESC,id DESC LIMIT 1),CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.email') END,CASE WHEN instr(email,'@')>0 AND instr(email,':')=0 AND instr(email,char(10))=0 AND instr(email,char(13))=0 THEN email END)=?2) ORDER BY provider,id LIMIT 2"
    } else {
        "SELECT id FROM accounts WHERE (?1 IS NULL OR provider=?1) AND ?2 IS NULL ORDER BY provider,id LIMIT 201"
    };
    let mut statement = connection.prepare(sql).map_err(db_error)?;
    let ids = statement
        .query_map(
            params![
                provider.map(Provider::cli_name),
                args.account.as_deref().map(str::trim)
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(db_error)?;
    let mut accounts = Vec::new();
    for id in ids {
        let id = id.map_err(db_error)?;
        accounts.push(db.get_account(&id)?.ok_or_else(|| {
            CautError::Config("Account disappeared from the history snapshot".into())
        })?);
    }
    if let Some(selector) = &args.account {
        if accounts.len() != 1 {
            return Err(CautError::Config(format!(
                "Account '{selector}' is missing or ambiguous; specify --provider or an exact accountId"
            )));
        }
        return Ok((accounts, false));
    }
    let truncated = accounts.len() > MAX_ACCOUNTS;
    accounts.truncate(MAX_ACCOUNTS);
    Ok((accounts, truncated))
}

fn recommendations(accounts: &[AccountAnalysis]) -> Vec<Recommendation> {
    let mut candidates = BTreeMap::new();
    for account in accounts {
        let Some(latest) = account
            .latest
            .as_ref()
            .filter(|latest| latest.recommendation_reason == "eligible")
        else {
            continue;
        };
        let Some(remaining) = latest.tightest_remaining_percent else {
            continue;
        };
        let key = (
            account.provider.clone(),
            latest.source.clone(),
            latest.kind.clone(),
            latest.window_minutes,
        );
        let candidate = Recommendation {
            provider: account.provider.clone(),
            source: latest.source.clone(),
            kind: latest.kind.clone(),
            window_minutes: latest.window_minutes,
            account_id: account.account_id.clone(),
            label: account.label.clone(),
            observed_at: latest.observed_at,
            tightest_remaining_percent: remaining,
            requires_live_validation: true,
        };
        let previous: &mut Recommendation =
            candidates.entry(key).or_insert_with(|| candidate.clone());
        let comparison = candidate
            .tightest_remaining_percent
            .total_cmp(&previous.tightest_remaining_percent);
        if comparison.is_gt()
            || (comparison.is_eq() && candidate.observed_at > previous.observed_at)
        {
            *previous = candidate;
        }
    }
    candidates.into_values().collect()
}

fn query(path: &Path, args: &AnalyticsArgs, now: DateTime<Utc>) -> Result<Report> {
    let (since, until) = args.bounds(now)?;
    let provider = args
        .provider
        .as_deref()
        .map(Provider::from_cli_name)
        .transpose()?;
    let mut report = Report {
        schema_version: "caut.v1",
        command: "accounts analytics",
        generated_at: now,
        since,
        until,
        window: args.scope.is_none().then_some(args.window),
        scope: args.scope.clone(),
        accounts_truncated: false,
        max_accounts: MAX_ACCOUNTS,
        max_observations_per_account: MAX_ACCOUNT_ROWS,
        max_total_observations: MAX_TOTAL_ROWS,
        accounts: Vec::new(),
        switches: SwitchSummary {
            max_events_per_namespace: MAX_SWITCH_EVENTS,
            ..SwitchSummary::default()
        },
        recommendations: Vec::new(),
        note: NOTE,
    };
    if !path.try_exists()? {
        return empty(report, args);
    }
    let mut connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
    connection
        .busy_timeout(StdDuration::from_secs(5))
        .map_err(db_error)?;
    connection
        .pragma_update(None, "query_only", true)
        .map_err(db_error)?;
    let transaction = connection.transaction().map_err(db_error)?;
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='accounts')",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !exists {
        return empty(report, args);
    }
    let (accounts, truncated) = accounts(&transaction, args, provider)?;
    report.accounts_truncated = truncated;
    let documented: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_snapshots') WHERE name='usage_json')", [], |row| row.get(0)).map_err(db_error)?;
    let mut remaining = MAX_TOTAL_ROWS;
    for account in &accounts {
        report.accounts.push(analyze(
            &transaction,
            account,
            args,
            &report,
            &mut remaining,
            documented,
        )?);
    }
    switch_counts(
        &transaction,
        &accounts,
        &mut report,
        provider,
        args.account.is_some(),
    )?;
    report.recommendations = recommendations(&report.accounts);
    Ok(report)
}

/// Serialize the same read-only fleet report used by the CLI for structured clients.
pub(crate) fn query_json(
    path: &Path,
    args: &AnalyticsArgs,
    now: DateTime<Utc>,
) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(query(path, args, now)?)?)
}

fn empty(report: Report, args: &AnalyticsArgs) -> Result<Report> {
    if args.account.is_some() {
        Err(CautError::Config(
            "No observed accounts in this history database".into(),
        ))
    } else {
        Ok(report)
    }
}

fn render(report: &Report, markdown: bool) -> String {
    let mut output = format!(
        "{}Account fleet analytics\n\n{} to {} (UTC)\n\n{}\n",
        if markdown { "# " } else { "" },
        report.since,
        report.until,
        report.note
    );
    if report.accounts_truncated
        || report
            .accounts
            .iter()
            .any(|account| account.observations_truncated)
        || report.switches.events_truncated
    {
        let _ = writeln!(
            output,
            "\nResults are truncated; narrow the provider/account/date filters for more complete coverage."
        );
    }
    for account in &report.accounts {
        render_account(&mut output, account, markdown);
    }
    render_counts(
        &mut output,
        "Saved selection outcomes in period",
        &report.switches.caut_default,
    );
    render_counts(
        &mut output,
        "Native login outcomes in period",
        &report.switches.native_login,
    );
    let _ = writeln!(
        output,
        "{} audit events have no attributable account in this report.",
        report.switches.unattributed_events
    );
    let _ = writeln!(
        output,
        "\n{}Candidates to verify live",
        if markdown { "## " } else { "" }
    );
    if report.recommendations.is_empty() {
        let _ = writeln!(
            output,
            "No account has sufficient fresh, complete and valid saved quota evidence."
        );
    }
    for candidate in &report.recommendations {
        let _ = writeln!(
            output,
            "- {} / {}: {} ({}) — {:.1}% remaining in its tightest measured constraint, observed {}. Verify live quotas before switching.",
            display_text(&candidate.provider, markdown),
            display_text(&candidate.source, markdown),
            display_text(
                candidate.label.as_deref().unwrap_or(&candidate.account_id),
                markdown
            ),
            display_text(&candidate.account_id, markdown),
            candidate.tightest_remaining_percent,
            candidate.observed_at
        );
    }
    output
}

fn render_counts(output: &mut String, scope: &str, counts: &Counts) {
    let _ = writeln!(
        output,
        "{scope}: {} succeeded, {} failed, {} pending",
        counts.succeeded, counts.failed, counts.pending
    );
}

fn render_account(output: &mut String, account: &AccountAnalysis, markdown: bool) {
    let label = display_text(
        account
            .label
            .as_deref()
            .or(account.email.as_deref())
            .unwrap_or(&account.account_id),
        markdown,
    );
    let _ = writeln!(
        output,
        "\n{}{} / {label} ({})",
        if markdown { "## " } else { "" },
        display_text(&account.provider, markdown),
        display_text(&account.account_id, markdown)
    );
    let _ = writeln!(
        output,
        "Observation status: {}; {} retained observations, {} duplicate and {} unavailable. Last observed: {}",
        account.observation_status,
        account.observations,
        account.duplicate_observations,
        account.unavailable_observations,
        account
            .last_observed_at
            .map_or_else(|| "never".into(), |at| at.to_rfc3339())
    );
    if let Some(reason) = account.reason {
        let _ = writeln!(output, "Quota analysis unavailable: {reason}");
    }
    if let Some(latest) = &account.latest {
        let _ = writeln!(
            output,
            "Latest quota: {}; recommendation: {}",
            latest.freshness, latest.recommendation_reason
        );
    }
    for cohort in &account.cohorts {
        let _ = writeln!(
            output,
            "- {} / {} / {} minutes: {} samples, {:.1}% sample mean, {:.1}% maximum; {:.2} observed consumption points across {} seconds ({} comparable, {} skipped intervals)",
            display_text(&cohort.source, markdown),
            display_text(cohort.kind.as_deref().unwrap_or("unscoped"), markdown),
            cohort
                .window_minutes
                .map_or_else(|| "unknown".into(), |minutes| minutes.to_string()),
            cohort.samples,
            cohort.sample_mean_used_percent,
            cohort.max_used_percent,
            cohort.observed_consumption_points,
            cohort.observed_interval_seconds,
            cohort.comparable_intervals,
            cohort.skipped_intervals
        );
    }
    for (scope, counts) in [
        (
            "Saved selections into account",
            &account.switches.caut_default_in,
        ),
        (
            "Saved selections away from account",
            &account.switches.caut_default_out,
        ),
        (
            "Native login transitions into account",
            &account.switches.native_login_in,
        ),
        (
            "Native login transitions away from account",
            &account.switches.native_login_out,
        ),
    ] {
        render_counts(output, scope, counts);
    }
}

pub(super) fn execute(args: &AnalyticsArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let report = query(&AppPaths::new().history_db_file(), args, Utc::now())?;
    if format == OutputFormat::Json {
        println!(
            "{}",
            if pretty {
                serde_json::to_string_pretty(&report)?
            } else {
                serde_json::to_string(&report)?
            }
        );
    } else {
        print!("{}", render(&report, format == OutputFormat::Md));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_dates_are_utc_and_offsets_resolve_to_the_same_instant() {
        let midnight = boundary("2026-03-01T00:00:00Z", false).unwrap();
        assert_eq!(boundary("2026-02-28", true).unwrap(), midnight);
        assert_eq!(
            boundary("2026-03-01T01:00:00+01:00", false).unwrap(),
            midnight
        );
        assert!(boundary("2026-02-30", false).is_err());
    }

    #[test]
    fn decreases_and_period_changes_cannot_add_consumption() {
        let at = boundary("2026-03-01T00:00:00Z", false).unwrap();
        let mut cohort = Cohort::default();
        let window = |used_percent, resets_at| RateWindow {
            used_percent,
            window_minutes: Some(300),
            resets_at: Some(resets_at),
            reset_description: None,
        };
        let reset = at + Duration::hours(5);
        for (minutes, used, reset) in [
            (0, 80.0, reset),
            (10, 20.0, reset),
            (20, 30.0, reset),
            (30, 70.0, reset + Duration::hours(1)),
        ] {
            cohort
                .observe(at + Duration::minutes(minutes), window(used, reset), 60)
                .unwrap();
        }
        assert_eq!(cohort.comparable_intervals, 1);
        assert_eq!(cohort.skipped_intervals, 2);
        assert_eq!(cohort.observed_interval_seconds, 600);
        assert!((cohort.observed_consumption_points - 10.0).abs() < f64::EPSILON);
    }
}
