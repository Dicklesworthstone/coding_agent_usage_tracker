//! Observed quota utilization by UTC time bucket, based on account history.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use clap::{Args, ValueEnum};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

use crate::cli::accounts::{display_text, resolve_account};
use crate::cli::args::OutputFormat;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::multi_account::decode_usage_document;
use crate::storage::{Account, AppPaths, MultiAccountDb};

#[derive(Debug, Args)]
pub struct PatternArgs {
    /// Restrict the registry to one provider
    #[arg(long)]
    provider: Option<String>,

    /// Select an observed account by registry ID, exact email, or exact label
    #[arg(long)]
    account: Option<String>,

    /// Analyze this many days of retained detailed observations
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u32).range(1..=3650))]
    days: u32,

    /// Group observations by a UTC time dimension
    #[arg(long, value_enum, default_value = "hour")]
    by: Dimension,

    /// Choose one quota slot so different allowances are never averaged together
    #[arg(long, value_enum, default_value = "primary")]
    window: Window,

    /// Select an exact model-scoped quota label instead of a numbered window
    #[arg(long, conflicts_with = "window", value_name = "LABEL")]
    scope: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Dimension {
    Hour,
    Weekday,
    WeekOfMonth,
    Month,
}

impl Dimension {
    const fn heading(self) -> &'static str {
        match self {
            Self::Hour => "Hour (UTC)",
            Self::Weekday => "Weekday (UTC)",
            Self::WeekOfMonth => "Week of month (UTC)",
            Self::Month => "Month (UTC)",
        }
    }

    fn bucket(self, time: DateTime<Utc>) -> u32 {
        match self {
            Self::Hour => time.hour(),
            Self::Weekday => time.weekday().num_days_from_monday(),
            Self::WeekOfMonth => time.day().div_ceil(7),
            Self::Month => time.month(),
        }
    }

    fn label(self, bucket: u32) -> String {
        match self {
            Self::Hour => format!("{bucket:02}:00"),
            Self::Weekday => {
                ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][bucket as usize].to_string()
            }
            Self::WeekOfMonth => format!("Week {bucket}"),
            Self::Month => format!("{bucket:02}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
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
struct PatternBucket {
    provider: String,
    account_id: String,
    account_label: Option<String>,
    source: String,
    kind: Option<String>,
    window_minutes: Option<i32>,
    bucket: String,
    samples: u32,
    average_used_percent: f64,
    max_used_percent: f64,
}

fn db_error(error: &rusqlite::Error) -> CautError {
    CautError::Other(anyhow::anyhow!("read quota patterns: {error}"))
}

pub(super) fn execute(args: &PatternArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    if args
        .scope
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err(CautError::Config("Scope label cannot be empty".into()));
    }
    let until = Utc::now();
    let since = until - Duration::days(i64::from(args.days));
    let buckets = query(&AppPaths::new().history_db_file(), args, since, until)?;
    if format == OutputFormat::Json {
        let output = serde_json::json!({
            "schemaVersion": "caut.v1", "command": "history patterns", "timezone": "UTC",
            "since": since, "until": until, "by": args.by, "scope": args.scope,
            "window": args.scope.is_none().then_some(args.window), "buckets": buckets
        });
        let json = if pretty {
            serde_json::to_string_pretty(&output)?
        } else {
            serde_json::to_string(&output)?
        };
        println!("{json}");
        return Ok(());
    }
    let markdown = format == OutputFormat::Md;
    println!(
        "Observed {} quota utilization (UTC), {since} to {until}",
        display_text(
            args.scope
                .as_deref()
                .unwrap_or_else(|| args.window.column()),
            markdown
        )
    );
    if buckets.is_empty() {
        println!("No matching account observations with this quota window.");
        return Ok(());
    }
    let heading = args.by.heading();
    println!(
        "\n| Provider | Account | Source | Kind | Window (min) | {heading} | Samples | Average used | Max used |"
    );
    println!("| --- | --- | --- | --- | ---: | --- | ---: | ---: | ---: |");
    for row in buckets {
        let id = display_text(&row.account_id, markdown);
        let account = if let Some(label) = &row.account_label {
            format!("{} ({id})", display_text(label, markdown))
        } else {
            id
        };
        let minutes = row
            .window_minutes
            .map_or_else(|| "—".to_string(), |n| n.to_string());
        println!(
            "| {} | {account} | {} | {} | {minutes} | {} | {} | {:.1}% | {:.1}% |",
            display_text(&row.provider, markdown),
            display_text(&row.source, markdown),
            display_text(row.kind.as_deref().unwrap_or("—"), markdown),
            row.bucket,
            row.samples,
            row.average_used_percent,
            row.max_used_percent
        );
    }
    Ok(())
}

fn query(
    path: &Path,
    args: &PatternArgs,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<PatternBucket>> {
    let provider = args
        .provider
        .as_deref()
        .map(Provider::from_cli_name)
        .transpose()?;
    if !path.try_exists()? {
        return empty(args);
    }
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| db_error(&error))?;
    let tx = conn.transaction().map_err(|error| db_error(&error))?;
    let registry: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='accounts')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| db_error(&error))?;
    if !registry {
        return empty(args);
    }
    let db = MultiAccountDb::new(&tx);
    let all = db.list_all_accounts(provider.map(Provider::cli_name))?;
    let accounts = if let Some(selector) = &args.account {
        std::slice::from_ref(resolve_account(&db, &all, selector)?)
    } else {
        all.as_slice()
    };
    if args.scope.is_some() {
        let documented: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_snapshots') WHERE name='usage_json')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| db_error(&error))?;
        if !documented {
            return Ok(Vec::new());
        }
    }
    let mut buckets = Vec::new();
    // Only these three enum-selected column prefixes enter the query. Parameters
    // bind all dates and account identifiers. Select the newest copy when a
    // monitor saved the same provider observation more than once.
    let fields = if args.scope.is_some() {
        "NULL AS used,NULL AS minutes,NULL AS resets,usage_json AS document".to_string()
    } else {
        let slot = args.window.column();
        format!(
            "{slot}_used_pct AS used,{slot}_window_minutes AS minutes,{slot}_resets_at AS resets,NULL AS document"
        )
    };
    let sql = format!(
        "SELECT fetched_at,source,used,minutes,document FROM (
            SELECT fetched_at,source,{fields},
                   row_number() OVER (PARTITION BY fetched_at,source ORDER BY id DESC) AS n
            FROM usage_snapshots WHERE account_id=?1 AND provider=?2
                AND julianday(fetched_at) BETWEEN julianday(?3) AND julianday(?4)
         ) WHERE n=1 AND (document IS NOT NULL OR (
                 typeof(used) IN ('integer','real') AND used>=0
                 AND (minutes IS NULL OR minutes>0)
                 AND (resets IS NULL OR julianday(resets)>julianday(fetched_at))))"
    );
    let mut stmt = tx.prepare(&sql).map_err(|error| db_error(&error))?;
    for account in accounts {
        buckets.extend(account_buckets(&mut stmt, account, args, since, until)?);
    }
    Ok(buckets)
}

fn empty(args: &PatternArgs) -> Result<Vec<PatternBucket>> {
    if args.account.is_some() {
        Err(CautError::Config(
            "No observed accounts in this history database".into(),
        ))
    } else {
        Ok(Vec::new())
    }
}

fn account_buckets(
    stmt: &mut rusqlite::Statement<'_>,
    account: &Account,
    args: &PatternArgs,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<PatternBucket>> {
    let mut groups = BTreeMap::new();
    let mut rows = stmt
        .query(params![
            account.id,
            account.provider,
            since.to_rfc3339(),
            until.to_rfc3339()
        ])
        .map_err(|error| db_error(&error))?;
    while let Some(row) = rows.next().map_err(|error| db_error(&error))? {
        let timestamp: String = row.get(0).map_err(|error| db_error(&error))?;
        let time = DateTime::parse_from_rfc3339(&timestamp)
            .map_err(|_| CautError::Config("Invalid quota observation timestamp".into()))?
            .to_utc();
        if time < since || time > until {
            continue;
        }
        let source: String = row.get(1).map_err(|error| db_error(&error))?;
        let bucket = args.by.bucket(time);
        let mut observe = |kind: Option<String>, minutes: Option<i32>, used: f64| -> Result<()> {
            if !used.is_finite() || used < 0.0 || minutes.is_some_and(|n| n <= 0) {
                return Ok(());
            }
            let key = (source.clone(), kind, minutes, bucket);
            let total: &mut Totals = groups.entry(key).or_default();
            total.observe(used)
        };
        if let Some(label) = &args.scope {
            let document: String = row.get(4).map_err(|error| db_error(&error))?;
            let usage = decode_usage_document(&document, time)?;
            let mut seen = HashSet::new();
            for scope in usage.scoped {
                if &scope.label != label
                    || scope.window.resets_at.is_some_and(|reset| reset <= time)
                {
                    continue;
                }
                if !seen.insert((scope.kind.clone(), scope.window.window_minutes)) {
                    return Err(CautError::Config(format!(
                        "Ambiguous scoped quota '{label}' in one saved observation"
                    )));
                }
                observe(
                    scope.kind,
                    scope.window.window_minutes,
                    scope.window.used_percent,
                )?;
            }
        } else {
            observe(
                None,
                row.get(3).map_err(|error| db_error(&error))?,
                row.get(2).map_err(|error| db_error(&error))?,
            )?;
        }
    }
    Ok(groups
        .into_iter()
        .map(|((source, kind, minutes, bucket), total)| PatternBucket {
            provider: account.provider.clone(),
            account_id: account.id.clone(),
            account_label: account.label.clone(),
            source,
            kind,
            window_minutes: minutes,
            bucket: args.by.label(bucket),
            samples: total.count,
            average_used_percent: total.mean,
            max_used_percent: total.max,
        })
        .collect())
}

#[derive(Default)]
struct Totals {
    count: u32,
    mean: f64,
    max: f64,
}

impl Totals {
    fn observe(&mut self, used: f64) -> Result<()> {
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| CautError::Config("Too many quota observations in a bucket".into()))?;
        self.mean += (used - self.mean) / f64::from(self.count);
        self.max = self.max.max(used);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_buckets_use_utc_including_a_partial_fifth_week() {
        let date = DateTime::parse_from_rfc3339("2026-03-01T02:00:00+03:00")
            .unwrap()
            .to_utc();
        assert_eq!(Dimension::Hour.bucket(date), 23);
        assert_eq!(Dimension::Weekday.bucket(date), 5);
        assert_eq!(Dimension::Month.bucket(date), 2);
        assert_eq!(Dimension::WeekOfMonth.bucket(date), 4);
        let date = DateTime::parse_from_rfc3339("2026-03-30T00:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(Dimension::WeekOfMonth.bucket(date), 5);
        assert_eq!(Dimension::Weekday.bucket(date), 0);
    }
}
