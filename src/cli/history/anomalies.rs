//! Historical usage spikes, measured against preceding comparable quota intervals.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use clap::{Args, ValueEnum};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

use crate::cli::accounts::{display_text, resolve_account};
use crate::cli::args::OutputFormat;
use crate::core::models::RateWindow;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::multi_account::decode_usage_document;
use crate::storage::{Account, AppPaths, MultiAccountDb};

const MAX_ACCOUNT_OBSERVATIONS: u32 = 20_000;
const NOTE: &str = "Usage spikes compare observed percentage-point increases per hour with preceding \
    intervals for the same account, source and quota. This is historical evidence, not a live health \
    check or a cost estimate. Missing observations and compacted history cannot establish normal \
    usage. Resets, counter decreases and long gaps are not treated as consumption.";

#[derive(Debug, Args)]
pub struct AnomalyArgs {
    /// Restrict the account registry to one provider
    #[arg(long)]
    provider: Option<String>,

    /// Select an observed account by registry ID, exact email, or exact label
    #[arg(long)]
    account: Option<String>,

    /// Analyze this many days of retained detailed observations
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u32).range(1..=3650))]
    days: u32,

    /// Choose a stable quota slot; model-dependent summaries require --scope
    #[arg(long, value_enum, default_value = "primary", conflicts_with = "scope")]
    window: Window,

    /// Analyze this exact named quota instead of a numbered window
    #[arg(long, value_name = "LABEL")]
    scope: Option<String>,

    /// Number of preceding comparable intervals in the rolling baseline
    #[arg(long, default_value = "20", value_parser = clap::value_parser!(u32).range(3..=1000))]
    baseline_intervals: u32,

    /// Minimum preceding intervals required before assessing a spike
    #[arg(long, default_value = "8", value_parser = clap::value_parser!(u32).range(3..=1000))]
    min_samples: u32,

    /// Standard deviations above the baseline mean required for a spike
    #[arg(long, default_value = "3")]
    sigma: f64,

    /// Also require this increase above the baseline, in percentage points/hour
    #[arg(long, default_value = "5", value_name = "POINTS_PER_HOUR")]
    min_increase: f64,

    /// Do not infer consumption across observation gaps longer than this
    #[arg(long, default_value = "60", value_parser = clap::value_parser!(u32).range(1..=1440))]
    max_gap_minutes: u32,

    /// Maximum number of recent anomalies to display
    #[arg(long, default_value = "100", value_parser = clap::value_parser!(u32).range(1..=1000))]
    limit: u32,
}

impl AnomalyArgs {
    fn validate(&self) -> Result<()> {
        if self.min_samples > self.baseline_intervals {
            return Err(CautError::Config(
                "--min-samples must not exceed --baseline-intervals".into(),
            ));
        }
        if !self.sigma.is_finite() || self.sigma <= 0.0 {
            return Err(CautError::Config(
                "--sigma must be a finite positive number".into(),
            ));
        }
        if !self.min_increase.is_finite() || self.min_increase <= 0.0 {
            return Err(CautError::Config(
                "--min-increase must be a finite positive number".into(),
            ));
        }
        if self
            .scope
            .as_deref()
            .is_some_and(|label| label.trim().is_empty())
        {
            return Err(CautError::Config("Scope label cannot be empty".into()));
        }
        Ok(())
    }

    fn meter(&self) -> &str {
        self.scope
            .as_deref()
            .unwrap_or_else(|| self.window.column())
    }

    fn unsupported_reason(&self, provider: &str) -> Option<&'static str> {
        if provider == "vertexai" {
            Some("Vertex allocation and rate gauges are not cumulative consumption counters")
        } else if self.scope.is_some() {
            None
        } else if matches!(provider, "gemini" | "copilot" | "minimax") {
            Some("This provider's summary can change quota identity; select an exact --scope label")
        } else if self.window == Window::Secondary
            && !matches!(
                provider,
                "claude" | "codex" | "factory" | "opencode" | "kimi" | "zai"
            )
            || self.window == Window::Tertiary
                && !matches!(provider, "factory" | "opencode" | "zai")
        {
            Some(
                "This provider has no stable cumulative counter in this slot; select --scope if available",
            )
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Window {
    Primary,
    Secondary,
    Tertiary,
}

impl Window {
    const fn column(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Tertiary => "tertiary",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AnomalyReport {
    schema_version: &'static str,
    command: &'static str,
    generated_at: DateTime<Utc>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    window: Option<Window>,
    scope: Option<String>,
    baseline_intervals: u32,
    min_samples: u32,
    sigma: f64,
    min_increase_percent_per_hour: f64,
    max_gap_minutes: u32,
    max_observations_per_account: u32,
    accounts: Vec<AccountAnalysis>,
    anomalies: Vec<Anomaly>,
    total_anomalies: u64,
    omitted_anomalies: u64,
    note: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountAnalysis {
    provider: String,
    account_id: String,
    account_label: Option<String>,
    observations: usize,
    duplicate_observations: usize,
    unavailable_observations: usize,
    observations_truncated: bool,
    reason: Option<&'static str>,
    series: Vec<SeriesAssessment>,
}

impl AccountAnalysis {
    fn new(account: &Account) -> Self {
        Self {
            provider: account.provider.clone(),
            account_id: account.id.clone(),
            account_label: account.label.clone(),
            observations: 0,
            duplicate_observations: 0,
            unavailable_observations: 0,
            observations_truncated: false,
            reason: None,
            series: Vec::new(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SeriesAssessment {
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    observations: u32,
    valid_intervals: u32,
    compared_intervals: u32,
    skipped_intervals: u32,
    spikes: u32,
    first_observed_at: Option<DateTime<Utc>>,
    last_observed_at: Option<DateTime<Utc>>,
    assessment: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Anomaly {
    provider: String,
    account_id: String,
    account_label: Option<String>,
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    #[serde(flatten)]
    evidence: Spike,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Spike {
    previous_observed_at: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    used_before_percent: f64,
    used_after_percent: f64,
    velocity_percent_per_hour: f64,
    baseline_mean_percent_per_hour: f64,
    baseline_std_dev: f64,
    baseline_samples: u32,
    threshold_percent_per_hour: f64,
    /// A flat baseline has no finite z-score; the absolute increase still applies.
    z_score: Option<f64>,
}

type SeriesKey = (String, Option<String>, Option<i32>);
type EventKey = (DateTime<Utc>, String, SeriesKey);

#[derive(Default)]
struct Events {
    recent: BTreeMap<EventKey, Anomaly>,
    total: u64,
}

impl Events {
    fn record(&mut self, account: &Account, key: &SeriesKey, evidence: Spike, limit: u32) {
        let event_key = (evidence.observed_at, account.id.clone(), key.clone());
        self.recent.insert(
            event_key,
            Anomaly {
                provider: account.provider.clone(),
                account_id: account.id.clone(),
                account_label: account.label.clone(),
                source: key.0.clone(),
                kind: key.1.clone(),
                window_minutes: key.2,
                evidence,
            },
        );
        self.total += 1;
        if self.recent.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
            self.recent.pop_first();
        }
    }
}

#[derive(Default)]
struct Series {
    previous: Option<(DateTime<Utc>, RateWindow)>,
    baseline: VecDeque<f64>,
    observations: u32,
    valid_intervals: u32,
    compared_intervals: u32,
    skipped_intervals: u32,
    spikes: u32,
    first_observed_at: Option<DateTime<Utc>>,
    last_observed_at: Option<DateTime<Utc>>,
}

impl Series {
    fn observe(
        &mut self,
        at: DateTime<Utc>,
        window: RateWindow,
        args: &AnomalyArgs,
    ) -> Option<Spike> {
        self.observations += 1;
        self.first_observed_at.get_or_insert(at);
        self.last_observed_at = Some(at);
        let used_percent = window.used_percent;
        let resets_at = window.resets_at;
        let (before_at, before) = self.previous.replace((at, window))?;
        let elapsed = (at - before_at).num_milliseconds();
        if elapsed < 1000
            || elapsed > i64::from(args.max_gap_minutes) * 60_000
            || before.resets_at != resets_at
            || before.used_percent > used_percent
        {
            self.skipped_intervals += 1;
            return None;
        }
        // elapsed is bounded by one day, so conversion is exact.
        #[allow(clippy::cast_precision_loss)]
        let velocity = (used_percent - before.used_percent) / (elapsed as f64 / 3_600_000.0);
        if !velocity.is_finite() {
            self.skipped_intervals += 1;
            return None;
        }
        self.valid_intervals += 1;
        let evidence = self
            .compare(velocity, args)
            .map(|(mean, deviation, threshold)| {
                let z_score = (deviation > 0.0)
                    .then(|| (velocity - mean) / deviation)
                    .filter(|score| score.is_finite());
                Spike {
                    previous_observed_at: before_at,
                    observed_at: at,
                    used_before_percent: before.used_percent,
                    used_after_percent: used_percent,
                    velocity_percent_per_hour: velocity,
                    baseline_mean_percent_per_hour: mean,
                    baseline_std_dev: deviation,
                    baseline_samples: u32::try_from(self.baseline.len()).unwrap_or(u32::MAX),
                    threshold_percent_per_hour: threshold,
                    z_score,
                }
            });
        // Assess before insertion: a candidate must not inflate its own baseline.
        self.baseline.push_back(velocity);
        if self.baseline.len() > usize::try_from(args.baseline_intervals).unwrap_or(usize::MAX) {
            self.baseline.pop_front();
        }
        evidence
    }

    fn compare(&mut self, velocity: f64, args: &AnomalyArgs) -> Option<(f64, f64, f64)> {
        let count = u32::try_from(self.baseline.len()).ok()?;
        if count < args.min_samples {
            return None;
        }
        let mut mean = 0.0;
        for (index, &sample) in self.baseline.iter().enumerate() {
            let count = f64::from(u32::try_from(index + 1).ok()?);
            mean += (sample - mean) / count;
        }
        // Scale before squaring so large finite readings cannot overflow variance.
        let scale = self
            .baseline
            .iter()
            .map(|sample| (sample - mean).abs())
            .fold(0.0, f64::max);
        let deviation = if scale == 0.0 {
            0.0
        } else {
            let normalized: f64 = self
                .baseline
                .iter()
                .map(|sample| ((sample - mean) / scale).powi(2))
                .sum();
            scale * (normalized / f64::from(count - 1)).sqrt()
        };
        let threshold = mean + (args.sigma * deviation).max(args.min_increase);
        if !threshold.is_finite() {
            return None;
        }
        self.compared_intervals += 1;
        if velocity <= threshold {
            return None;
        }
        self.spikes += 1;
        Some((mean, deviation, threshold))
    }

    fn assessment(&self, key: SeriesKey) -> SeriesAssessment {
        SeriesAssessment {
            source: key.0,
            kind: key.1,
            window_minutes: key.2,
            observations: self.observations,
            valid_intervals: self.valid_intervals,
            compared_intervals: self.compared_intervals,
            skipped_intervals: self.skipped_intervals,
            spikes: self.spikes,
            first_observed_at: self.first_observed_at,
            last_observed_at: self.last_observed_at,
            assessment: if self.spikes > 0 {
                "spikesDetected"
            } else if self.compared_intervals == 0 {
                "insufficientData"
            } else {
                "noSpikesDetected"
            },
        }
    }
}

struct Reading {
    at: DateTime<Utc>,
    source: String,
    used: Option<f64>,
    minutes: Option<i32>,
    reset: Option<String>,
    document: Option<String>,
}

impl Reading {
    fn windows(&self, args: &AnomalyArgs) -> Result<Vec<(Option<String>, RateWindow)>> {
        if let Some(label) = &args.scope {
            let Some(document) = &self.document else {
                return Ok(Vec::new());
            };
            let usage = decode_usage_document(document, self.at)?;
            let mut seen = BTreeSet::new();
            let mut windows = Vec::new();
            for scope in usage
                .scoped
                .into_iter()
                .filter(|scope| &scope.label == label)
            {
                if !seen.insert((scope.kind.clone(), scope.window.window_minutes)) {
                    return Err(CautError::Config(
                        "Ambiguous named quota in a saved observation".into(),
                    ));
                }
                windows.push((scope.kind, scope.window));
            }
            Ok(windows)
        } else if let Some(used) = self.used {
            Ok(vec![(
                None,
                RateWindow {
                    used_percent: used,
                    window_minutes: self.minutes,
                    resets_at: self.reset.as_deref().map(parse_time).transpose()?,
                    reset_description: None,
                },
            )])
        } else {
            Ok(Vec::new())
        }
    }
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.to_utc())
        .map_err(|_| CautError::Config("Invalid quota observation timestamp".into()))
}

fn db_error(error: rusqlite::Error) -> CautError {
    let message = format!("read usage anomalies: {error}");
    CautError::Other(anyhow::Error::new(error).context(message))
}

pub(super) fn execute(args: &AnomalyArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let report = analyze(&AppPaths::new().history_db_file(), args, Utc::now())?;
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
        print!(
            "{}",
            render(&report, args.meter(), format == OutputFormat::Md)
        );
    }
    Ok(())
}

fn analyze(path: &Path, args: &AnomalyArgs, now: DateTime<Utc>) -> Result<AnomalyReport> {
    args.validate()?;
    let provider = args
        .provider
        .as_deref()
        .map(Provider::from_cli_name)
        .transpose()?;
    let since = now - Duration::days(i64::from(args.days));
    let mut report = AnomalyReport {
        schema_version: "caut.v1",
        command: "history anomalies",
        generated_at: now,
        since,
        until: now,
        window: args.scope.is_none().then_some(args.window),
        scope: args.scope.clone(),
        baseline_intervals: args.baseline_intervals,
        min_samples: args.min_samples,
        sigma: args.sigma,
        min_increase_percent_per_hour: args.min_increase,
        max_gap_minutes: args.max_gap_minutes,
        max_observations_per_account: MAX_ACCOUNT_OBSERVATIONS,
        accounts: Vec::new(),
        anomalies: Vec::new(),
        total_anomalies: 0,
        omitted_anomalies: 0,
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
    let tx = connection.transaction().map_err(db_error)?;
    let registered: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='accounts')",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !registered {
        return empty(report, args);
    }
    let db = MultiAccountDb::new(&tx);
    let registry = db.list_all_accounts(provider.map(Provider::cli_name))?;
    let accounts = if let Some(selector) = &args.account {
        std::slice::from_ref(resolve_account(&db, &registry, selector)?)
    } else {
        registry.as_slice()
    };
    let documented: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_snapshots') WHERE name='usage_json')", [], |row| row.get(0)
    ).map_err(db_error)?;
    let mut events = Events::default();
    for account in accounts {
        report.accounts.push(analyze_account(
            &tx,
            account,
            args,
            since,
            now,
            documented,
            &mut events,
        )?);
    }
    report.total_anomalies = events.total;
    report.omitted_anomalies =
        events.total - u64::try_from(events.recent.len()).unwrap_or(u64::MAX);
    report.anomalies = events.recent.into_values().rev().collect();
    Ok(report)
}

fn empty(report: AnomalyReport, args: &AnomalyArgs) -> Result<AnomalyReport> {
    if args.account.is_some() {
        Err(CautError::Config(
            "No observed accounts in this history database".into(),
        ))
    } else {
        Ok(report)
    }
}

#[allow(clippy::too_many_arguments)]
fn analyze_account(
    connection: &Connection,
    account: &Account,
    args: &AnomalyArgs,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    documented: bool,
    events: &mut Events,
) -> Result<AccountAnalysis> {
    let mut result = AccountAnalysis::new(account);
    if let Some(reason) = args.unsupported_reason(&account.provider) {
        result.reason = Some(reason);
        return Ok(result);
    }
    if args.scope.is_some() && !documented {
        result.reason = Some("Legacy history does not retain named quotas");
        return Ok(result);
    }
    let (readings, duplicates, truncated) = load_readings(connection, account, args, since, until)?;
    result.observations = readings.len();
    result.duplicate_observations = duplicates;
    result.observations_truncated = truncated;
    let mut series = BTreeMap::<SeriesKey, Series>::new();
    for reading in readings {
        let windows: Vec<_> = reading
            .windows(args)?
            .into_iter()
            .filter(|(_, window)| {
                window.used_percent.is_finite()
                    && window.used_percent >= 0.0
                    && window.window_minutes.is_none_or(|minutes| minutes > 0)
                    && window.resets_at.is_none_or(|reset| reset > reading.at)
            })
            .collect();
        if windows.is_empty() {
            result.unavailable_observations += 1;
        }
        let present: BTreeSet<_> = windows
            .iter()
            .map(|(kind, window)| (kind.clone(), window.window_minutes))
            .collect();
        for ((source, kind, minutes), state) in &mut series {
            if source == &reading.source && !present.contains(&(kind.clone(), *minutes)) {
                // Missing or retyped quotas break continuity, including a quota
                // that later reappears with its old name or window duration.
                state.previous = None;
            }
        }
        for (kind, window) in windows {
            let key = (reading.source.clone(), kind, window.window_minutes);
            if let Some(spike) = series
                .entry(key.clone())
                .or_default()
                .observe(reading.at, window, args)
            {
                events.record(account, &key, spike, args.limit);
            }
        }
    }
    result.series = series
        .into_iter()
        .map(|(key, state)| state.assessment(key))
        .collect();
    if result.series.is_empty() {
        result.reason = Some("No retained observations with a valid matching quota");
    }
    Ok(result)
}

fn load_readings(
    connection: &Connection,
    account: &Account,
    args: &AnomalyArgs,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<(Vec<Reading>, usize, bool)> {
    // Column names are chosen only by this enum, never interpolated user input.
    let fields = if args.scope.is_some() {
        "NULL,NULL,NULL,usage_json".to_string()
    } else {
        let slot = args.window.column();
        format!("{slot}_used_pct,{slot}_window_minutes,{slot}_resets_at,NULL")
    };
    let sql = format!(
        "SELECT fetched_at,source,{fields} FROM usage_snapshots
         WHERE account_id=?1 AND provider=?2 AND (julianday(fetched_at) IS NULL OR
             julianday(fetched_at) BETWEEN julianday(?3) AND julianday(?4))
         ORDER BY julianday(fetched_at) DESC,id DESC LIMIT ?5"
    );
    let mut stmt = connection.prepare(&sql).map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            account.id,
            account.provider,
            since.to_rfc3339(),
            until.to_rfc3339(),
            MAX_ACCOUNT_OBSERVATIONS + 1
        ])
        .map_err(db_error)?;
    let mut unique = BTreeMap::new();
    let mut duplicates = 0;
    let mut scanned = 0;
    let mut truncated = false;
    while let Some(row) = rows.next().map_err(db_error)? {
        if scanned == MAX_ACCOUNT_OBSERVATIONS {
            truncated = true;
            break;
        }
        scanned += 1;
        let at = parse_time(&row.get::<_, String>(0).map_err(db_error)?)?;
        if at < since || at > until {
            continue;
        }
        let source: String = row.get(1).map_err(db_error)?;
        let key = (at, source.clone());
        let std::collections::btree_map::Entry::Vacant(entry) = unique.entry(key) else {
            duplicates += 1;
            continue;
        };
        entry.insert(Reading {
            at,
            source,
            used: row.get(2).map_err(db_error)?,
            minutes: row.get(3).map_err(db_error)?,
            reset: row.get(4).map_err(db_error)?,
            document: row.get(5).map_err(db_error)?,
        });
    }
    Ok((unique.into_values().collect(), duplicates, truncated))
}

fn render(report: &AnomalyReport, meter: &str, markdown: bool) -> String {
    use std::fmt::Write as _;
    let mut output = format!(
        "{}Usage anomalies — {}\n\n{} to {} (UTC)\n\n",
        if markdown { "# " } else { "" },
        display_text(meter, markdown),
        report.since,
        report.until
    );
    let _ = writeln!(
        output,
        "{} spike(s) detected; {} displayed.\n",
        report.total_anomalies,
        report.anomalies.len()
    );
    for anomaly in &report.anomalies {
        let label = anomaly
            .account_label
            .as_deref()
            .unwrap_or(&anomaly.account_id);
        let evidence = &anomaly.evidence;
        let _ = writeln!(
            output,
            "- {} | {} / {} | {}: {:.2} points/hour (baseline {:.2}, threshold {:.2}; {} prior intervals)",
            evidence.observed_at,
            display_text(&anomaly.provider, markdown),
            display_text(label, markdown),
            display_text(&anomaly.source, markdown),
            evidence.velocity_percent_per_hour,
            evidence.baseline_mean_percent_per_hour,
            evidence.threshold_percent_per_hour,
            evidence.baseline_samples
        );
    }
    if report.accounts.is_empty() {
        output.push_str("No observed accounts. Run caut usage or caut serve to collect history.\n");
    }
    for account in &report.accounts {
        let label = account
            .account_label
            .as_deref()
            .unwrap_or(&account.account_id);
        let account_name = format!(
            "{} / {}",
            display_text(&account.provider, markdown),
            display_text(label, markdown)
        );
        if let Some(reason) = account.reason {
            let _ = writeln!(output, "{account_name}: insufficient data — {reason}.");
        }
        if account.observations_truncated {
            let _ = writeln!(
                output,
                "{account_name}: analyzed only the latest {} saved rows; older observations were not examined.",
                report.max_observations_per_account
            );
        }
        for series in &account.series {
            let _ = writeln!(
                output,
                "{account_name} ({}{}): {} — {} intervals assessed, {} skipped, {} spike(s).",
                display_text(&series.source, markdown),
                series
                    .kind
                    .as_ref()
                    .map_or_else(String::new, |kind| format!(
                        " / {}",
                        display_text(kind, markdown)
                    )),
                if series.compared_intervals == 0 {
                    "insufficient baseline"
                } else {
                    "historical comparison"
                },
                series.compared_intervals,
                series.skipped_intervals,
                series.spikes
            );
        }
    }
    let _ = writeln!(output, "\n{}", report.note);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::ScopedWindow;
    use crate::storage::{HistoryStore, SnapshotTrigger};
    use crate::test_utils::make_test_provider_payload_minimal;

    const fn settings() -> AnomalyArgs {
        AnomalyArgs {
            provider: None,
            account: None,
            days: 30,
            window: Window::Primary,
            scope: None,
            baseline_intervals: 5,
            min_samples: 3,
            sigma: 3.0,
            min_increase: 5.0,
            max_gap_minutes: 60,
            limit: 100,
        }
    }

    fn base() -> DateTime<Utc> {
        parse_time("2026-10-01T00:00:00Z").unwrap()
    }

    fn meter(used: f64) -> RateWindow {
        RateWindow {
            used_percent: used,
            window_minutes: Some(300),
            resets_at: Some(base() + Duration::hours(5)),
            reset_description: None,
        }
    }

    fn baseline() -> Series {
        let mut state = Series::default();
        for index in 0..4 {
            assert!(
                state
                    .observe(
                        base() + Duration::minutes(index * 15),
                        meter(f64::from(i32::try_from(index).unwrap()) / 4.0),
                        &settings(),
                    )
                    .is_none()
            );
        }
        state
    }

    #[test]
    fn spike_uses_only_the_preceding_baseline_and_handles_zero_variance() {
        let mut state = baseline();
        let event = state
            .observe(base() + Duration::hours(1), meter(2.75), &settings())
            .unwrap();
        assert_eq!(event.baseline_samples, 3);
        assert!((event.velocity_percent_per_hour - 8.0).abs() < f64::EPSILON);
        assert!((event.baseline_mean_percent_per_hour - 1.0).abs() < f64::EPSILON);
        assert!((event.threshold_percent_per_hour - 6.0).abs() < f64::EPSILON);
        assert_eq!(event.z_score, None);
        assert_eq!(state.compared_intervals, 1);
        assert!(serde_json::to_string(&event).is_ok());
    }

    #[test]
    fn equal_threshold_and_insufficient_history_do_not_claim_a_spike() {
        let mut state = baseline();
        assert!(
            state
                .observe(base() + Duration::hours(1), meter(2.25), &settings())
                .is_none()
        );
        assert_eq!(state.compared_intervals, 1);
        assert_eq!(state.spikes, 0);
        let mut early = Series::default();
        early.observe(base(), meter(0.0), &settings());
        assert!(
            early
                .observe(base() + Duration::minutes(15), meter(40.0), &settings())
                .is_none()
        );
        let summary = early.assessment(("oauth".into(), None, Some(300)));
        assert_eq!(summary.assessment, "insufficientData");
        assert_eq!(summary.compared_intervals, 0);
    }

    #[test]
    fn reset_changes_counter_drops_long_gaps_and_subsecond_samples_break_intervals() {
        let cases = [
            (
                base() + Duration::hours(1),
                RateWindow {
                    resets_at: Some(base() + Duration::hours(6)),
                    ..meter(40.0)
                },
            ),
            (base() + Duration::hours(1), meter(0.1)),
            (base() + Duration::hours(2), meter(90.0)),
            (
                base() + Duration::minutes(45) + Duration::milliseconds(999),
                meter(40.0),
            ),
        ];
        for (at, window) in cases {
            let mut state = baseline();
            assert!(state.observe(at, window, &settings()).is_none());
            assert_eq!(state.baseline.len(), 3);
            assert_eq!(state.skipped_intervals, 1);
            assert_eq!(state.compared_intervals, 0);
        }
    }

    #[test]
    fn baseline_is_bounded_and_variance_is_numerically_stable() {
        let mut state = Series::default();
        let mut args = settings();
        args.baseline_intervals = 3;
        for index in 0..20 {
            state.observe(
                base() + Duration::minutes(index),
                meter(f64::from(i32::try_from(index).unwrap())),
                &args,
            );
        }
        assert_eq!(state.baseline.len(), 3);
        assert_eq!(state.compared_intervals, 16);
        assert_eq!(state.spikes, 0);
        state.baseline = [1e200, 1e200, 1e200].into();
        let event = state.compare(2e200, &args).unwrap();
        assert!(event.0.is_finite() && event.1.is_finite() && event.2.is_finite());
    }

    fn store() -> (tempfile::TempDir, HistoryStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&temp.path().join("history.sqlite")).unwrap();
        (temp, store)
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        store: &HistoryStore,
        provider: &str,
        account: &str,
        source: &str,
        index: i64,
        used: f64,
        scope: Option<(&str, &str)>,
    ) -> i64 {
        let mut payload = make_test_provider_payload_minimal(provider, source);
        payload.account = Some(account.into());
        payload.usage.updated_at = base() + Duration::minutes(index * 15);
        payload.usage.primary = Some(meter(used));
        if let Some((label, kind)) = scope {
            payload.usage.scoped.push(ScopedWindow {
                label: label.into(),
                kind: Some(kind.into()),
                severity: None,
                is_active: false,
                window: meter(used),
            });
        }
        store
            .record_fetch(&payload, SnapshotTrigger::Periodic, Some(account), None)
            .unwrap()
    }

    #[test]
    fn account_and_source_baselines_are_separate_and_duplicate_observations_do_not_train_them() {
        let (temp, store) = store();
        for index in 0..4 {
            let used = f64::from(i32::try_from(index).unwrap()) / 4.0;
            record(&store, "claude", "work", "oauth", index, used, None);
            record(&store, "claude", "work", "oauth", index, used, None);
        }
        record(&store, "claude", "work", "oauth", 4, 2.75, None);
        record(&store, "claude", "work", "web", 4, 90.0, None);
        record(&store, "claude", "spare", "oauth", 4, 99.0, None);
        let path = temp.path().join("history.sqlite");
        let report = analyze(&path, &settings(), base() + Duration::days(1)).unwrap();
        assert_eq!(report.total_anomalies, 1);
        assert_eq!(report.anomalies[0].account_label.as_deref(), Some("work"));
        assert_eq!(report.anomalies[0].source, "oauth");
        let work = report
            .accounts
            .iter()
            .find(|row| row.account_label.as_deref() == Some("work"))
            .unwrap();
        assert_eq!(work.duplicate_observations, 4);
        assert_eq!(work.series.len(), 2);
        assert_eq!(
            work.series
                .iter()
                .find(|row| row.source == "web")
                .unwrap()
                .assessment,
            "insufficientData"
        );
        let spare = report
            .accounts
            .iter()
            .find(|row| row.account_label.as_deref() == Some("spare"))
            .unwrap();
        assert_eq!(spare.series[0].assessment, "insufficientData");
    }

    #[test]
    fn invalid_and_missing_quota_readings_do_not_bridge_an_unknown_interval() {
        let (temp, store) = store();
        for index in 0..4 {
            record(
                &store,
                "claude",
                "work",
                "oauth",
                index,
                f64::from(i32::try_from(index).unwrap()) / 4.0,
                None,
            );
        }
        record(&store, "claude", "work", "oauth", 4, -1.0, None);
        record(&store, "claude", "work", "oauth", 5, 90.0, None);
        let path = temp.path().join("history.sqlite");
        let report = analyze(&path, &settings(), base() + Duration::days(1)).unwrap();
        assert_eq!(report.total_anomalies, 0);
        assert_eq!(report.accounts[0].unavailable_observations, 1);
        assert_eq!(report.accounts[0].series[0].valid_intervals, 3);
        assert_eq!(report.accounts[0].series[0].compared_intervals, 0);
    }

    #[test]
    fn named_scopes_preserve_kind_and_dynamic_summary_identity() {
        let (temp, store) = store();
        for index in 0..4 {
            record(
                &store,
                "gemini",
                "work",
                "oauth",
                index,
                f64::from(i32::try_from(index).unwrap()) / 4.0,
                Some(("gemini-pro", "requests")),
            );
        }
        record(
            &store,
            "gemini",
            "work",
            "oauth",
            4,
            90.0,
            Some(("gemini-flash", "requests")),
        );
        record(
            &store,
            "gemini",
            "work",
            "oauth",
            5,
            90.0,
            Some(("gemini-pro", "tokens")),
        );
        record(
            &store,
            "gemini",
            "work",
            "oauth",
            6,
            90.0,
            Some(("gemini-pro", "requests")),
        );
        let path = temp.path().join("history.sqlite");
        let now = base() + Duration::days(1);
        let summary = analyze(&path, &settings(), now).unwrap();
        assert!(summary.accounts[0].reason.unwrap().contains("--scope"));
        assert_eq!(summary.total_anomalies, 0);
        let mut args = settings();
        args.scope = Some("gemini-pro".into());
        let named = analyze(&path, &args, now).unwrap();
        assert_eq!(named.total_anomalies, 0);
        assert_eq!(named.accounts[0].series.len(), 2);
        assert_eq!(named.accounts[0].unavailable_observations, 1);
        assert!(
            named.accounts[0]
                .series
                .iter()
                .all(|series| series.compared_intervals == 0)
        );
    }

    #[test]
    fn date_offsets_deduplicate_instant_and_the_newest_saved_copy_wins() {
        let (temp, store) = store();
        for index in 0..4 {
            record(
                &store,
                "codex",
                "work",
                "oauth",
                index,
                f64::from(i32::try_from(index).unwrap()) / 4.0,
                None,
            );
        }
        let old = record(&store, "codex", "work", "oauth", 4, 90.0, None);
        let newest = record(&store, "codex", "work", "oauth", 4, 1.0, None);
        let path = temp.path().join("history.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE usage_snapshots SET fetched_at='2026-10-01T03:00:00+02:00' WHERE id=?1",
            [old],
        )
        .unwrap();
        let report = analyze(&path, &settings(), base() + Duration::days(1)).unwrap();
        assert_eq!(report.accounts[0].duplicate_observations, 1);
        assert_eq!(report.accounts[0].observations, 5);
        assert_eq!(report.total_anomalies, 0);
        let still_exists: i64 = conn
            .query_row(
                "SELECT count(*) FROM usage_snapshots WHERE id=?1",
                [newest],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still_exists, 1);
    }

    #[test]
    fn evidence_limits_retain_the_newest_spikes_without_hiding_the_total() {
        let account = Account::new("claude", "private-registry-key").with_label("work");
        let key = ("oauth".into(), None, Some(300));
        let mut events = Events::default();
        for hour in [3, 1, 2] {
            let mut series = baseline();
            let mut spike = series
                .observe(base() + Duration::hours(1), meter(2.75), &settings())
                .unwrap();
            spike.observed_at = base() + Duration::hours(hour);
            events.record(&account, &key, spike, 2);
        }
        assert_eq!(events.total, 3);
        assert_eq!(events.recent.len(), 2);
        assert_eq!(
            events.recent.first_key_value().unwrap().0.0,
            base() + Duration::hours(2)
        );
        assert!(
            !serde_json::to_string(&events.recent.values().collect::<Vec<_>>())
                .unwrap()
                .contains("private-registry-key")
        );
    }

    #[test]
    fn empty_history_and_invalid_settings_do_not_create_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing.sqlite");
        let report = analyze(&path, &settings(), base()).unwrap();
        assert!(report.accounts.is_empty());
        assert!(!path.exists());
        let mut args = settings();
        args.min_samples = 6;
        assert!(analyze(&path, &args, base()).is_err());
        args = settings();
        args.sigma = f64::NAN;
        assert!(analyze(&path, &args, base()).is_err());
        args = settings();
        args.min_increase = f64::INFINITY;
        assert!(analyze(&path, &args, base()).is_err());
        args = settings();
        args.provider = Some("unknown-provider".into());
        assert!(analyze(&path, &args, base()).is_err());
        args = settings();
        args.account = Some("missing".into());
        assert!(analyze(&path, &args, base()).is_err());
        assert!(!path.exists());
    }
}
