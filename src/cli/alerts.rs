//! Inspect detected quota and budget alerts without contacting providers.

mod budgets;

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use clap::{Args, Subcommand};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde::ser::SerializeSeq;

use crate::cli::args::{ExportFormat, OutputFormat};
use crate::core::provider::Provider;
use crate::core::quota_alerts::AlertCondition;
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use crate::storage::alerts::{AlertFilter, AlertHistory, AlertKind, RecordedAlert};

const NOTE: &str = "Recorded alerts describe usage when each warning was detected.";

/// Inspect historical quota/budget warnings or export quota alerts for analysis.
#[derive(Debug, Subcommand)]
pub enum AlertsCommand {
    /// List recent alerts, newest first
    List(AlertListArgs),
    /// Export matching alerts to JSON or CSV without a default time cutoff
    Export(AlertExportArgs),
    /// List recorded cost and quota budget warnings, breaches, and coverage gaps
    Budgets(budgets::BudgetAlertArgs),
}

#[derive(Debug, Clone, Default, Args)]
pub struct AlertFilters {
    /// Filter by provider
    #[arg(short, long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Exact account label or email recorded with the alert
    #[arg(long, value_name = "ACCOUNT")]
    pub account: Option<String>,

    /// Condition type: threshold or forecast
    #[arg(long, value_name = "KIND")]
    pub kind: Option<AlertKind>,

    /// Include detections at/after this RFC3339 timestamp or UTC calendar date
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// Include detections through this RFC3339 timestamp or complete UTC date
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,
}

#[derive(Debug, Args)]
pub struct AlertListArgs {
    #[command(flatten)]
    pub filters: AlertFilters,

    /// Maximum rows to display (1-10000)
    #[arg(short, long, default_value = "100", value_parser = clap::value_parser!(u32).range(1..=10000))]
    pub limit: u32,
}

#[derive(Debug, Args)]
pub struct AlertExportArgs {
    #[command(flatten)]
    pub filters: AlertFilters,

    /// Export format: json or csv
    #[arg(long, short = 'f', default_value = "json", value_name = "FORMAT")]
    pub export_format: ExportFormat,

    /// Create an output file; existing files are preserved (default: stdout)
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Optional maximum number of alerts to export
    #[arg(short, long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub limit: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlertsOutput<T> {
    schema_version: &'static str,
    command: &'static str,
    generated_at: DateTime<Utc>,
    alerts: T,
    count: usize,
    note: &'static str,
}

/// Execute an alert-history command using a read-only database connection.
///
/// # Errors
/// Returns an error for invalid filters, corrupt history, database failures,
/// or output errors. An existing export destination is never overwritten.
pub fn execute(command: &AlertsCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    let path = AppPaths::new().history_db_file();
    match command {
        AlertsCommand::List(args) => {
            let filter = make_filter(&args.filters, Some(args.limit))?;
            let alerts = with_history(&path, |history| {
                history.map_or_else(|| Ok(Vec::new()), |history| history.list(&filter))
            })?;
            let output = AlertsOutput {
                schema_version: "caut.v1",
                command: "alerts list",
                generated_at: Utc::now(),
                count: alerts.len(),
                alerts,
                note: NOTE,
            };
            if format == OutputFormat::Json {
                write_json(&mut std::io::stdout().lock(), &output, pretty)?;
            } else {
                std::io::stdout().lock().write_all(
                    render_text(&output.alerts, format == OutputFormat::Md).as_bytes(),
                )?;
            }
        }
        AlertsCommand::Export(args) => {
            let count = export(&path, args, pretty)?;
            if let Some(output) = &args.output {
                eprintln!("Exported {count} quota alerts to {}", output.display());
            }
        }
        AlertsCommand::Budgets(args) => budgets::execute(args, format, pretty)?,
    }
    Ok(())
}

fn make_filter(args: &AlertFilters, limit: Option<u32>) -> Result<AlertFilter> {
    let filter = AlertFilter {
        provider: args
            .provider
            .as_deref()
            .map(Provider::from_cli_name)
            .transpose()?,
        account: args.account.clone(),
        kind: args.kind,
        since: args
            .since
            .as_deref()
            .map(|date| parse_date(date, false))
            .transpose()?,
        until: args
            .until
            .as_deref()
            .map(|date| parse_date(date, true))
            .transpose()?,
        limit: limit
            .map(|value| {
                usize::try_from(value)
                    .map_err(|_| CautError::Config("Alert limit is too large".into()))
            })
            .transpose()?,
    };
    filter.validate()?;
    Ok(filter)
}

fn parse_date(value: &str, end_of_day: bool) -> Result<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| CautError::Config("Alert dates must be RFC3339 or YYYY-MM-DD".into()))?;
    let time = if end_of_day {
        date.and_hms_nano_opt(23, 59, 59, 999_999_999)
    } else {
        date.and_hms_opt(0, 0, 0)
    };
    time.map(|time| time.and_utc())
        .ok_or_else(|| CautError::Config("Alert date is outside the supported range".into()))
}

fn with_history<T>(
    path: &Path,
    read: impl FnOnce(Option<AlertHistory<'_>>) -> Result<T>,
) -> Result<T> {
    if !path.try_exists()? {
        return read(None);
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| CautError::Other(anyhow::anyhow!("open alert history: {error}")))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| CautError::Other(anyhow::anyhow!("set alert history timeout: {error}")))?;
    // Export validation and writing share one read snapshot, including while
    // another monitor appends events. This transaction performs no migrations.
    let transaction = connection
        .transaction()
        .map_err(|error| CautError::Other(anyhow::anyhow!("read alert history: {error}")))?;
    read(Some(AlertHistory::new(&transaction)))
}

fn export(path: &Path, args: &AlertExportArgs, pretty: bool) -> Result<usize> {
    let filter = make_filter(&args.filters, args.limit)?;
    with_history(path, |history| {
        // Validate selected documents before creating output. This first pass
        // uses constant memory; the same read transaction streams the export.
        let count = history
            .as_ref()
            .map_or(Ok(0), |history| history.visit(&filter, |_| Ok(())))?;
        let writer: Box<dyn Write> = if let Some(output) = &args.output {
            Box::new(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(output)?,
            )
        } else {
            Box::new(std::io::stdout().lock())
        };
        let mut writer = BufWriter::new(writer);
        match args.export_format {
            ExportFormat::Json => {
                let output = AlertsOutput {
                    schema_version: "caut.v1",
                    command: "alerts export",
                    generated_at: Utc::now(),
                    alerts: ExportRows {
                        history: history.as_ref(),
                        filter: &filter,
                        count,
                    },
                    count,
                    note: NOTE,
                };
                write_json(&mut writer, &output, pretty)?;
            }
            ExportFormat::Csv => {
                write_csv(&mut writer, history.as_ref(), &filter)?;
            }
        }
        writer.flush()?;
        Ok(count)
    })
}

/// Serialize rows through a visitor so even pretty JSON exports stay bounded.
struct ExportRows<'a, 'connection> {
    history: Option<&'a AlertHistory<'connection>>,
    filter: &'a AlertFilter,
    count: usize,
}

impl Serialize for ExportRows<'_, '_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut rows = serializer.serialize_seq(Some(self.count))?;
        if let Some(history) = self.history {
            history
                .visit(self.filter, |alert| {
                    rows.serialize_element(&alert).map_err(|error| {
                        CautError::Other(anyhow::anyhow!("write alert JSON: {error}"))
                    })
                })
                .map_err(serde::ser::Error::custom)?;
        }
        rows.end()
    }
}

fn write_json(writer: &mut dyn Write, value: &impl Serialize, pretty: bool) -> Result<()> {
    if pretty {
        serde_json::to_writer_pretty(&mut *writer, value)?;
    } else {
        serde_json::to_writer(&mut *writer, value)?;
    }
    writeln!(writer)?;
    Ok(())
}

fn write_csv(
    writer: &mut dyn Write,
    history: Option<&AlertHistory<'_>>,
    filter: &AlertFilter,
) -> Result<()> {
    writeln!(
        writer,
        "id,recorded_at,observed_at,origin,provider,source,account,quota,kind,used_percent,threshold_percent,within_minutes,time_to_limit_seconds,resets_at"
    )?;
    if let Some(history) = history {
        history.visit(filter, |row| {
            let (kind, threshold, minutes, seconds) = match row.alert.condition {
                AlertCondition::Threshold { percent } => (
                    "threshold",
                    percent.to_string(),
                    String::new(),
                    String::new(),
                ),
                AlertCondition::Forecast {
                    within_minutes,
                    seconds,
                } => (
                    "forecast",
                    String::new(),
                    within_minutes.to_string(),
                    seconds.to_string(),
                ),
            };
            let fields = [
                row.id.to_string(),
                row.recorded_at.to_rfc3339(),
                row.alert.observed_at.to_rfc3339(),
                row.origin.as_str().to_string(),
                row.alert.provider,
                row.alert.source,
                row.alert.account.unwrap_or_default(),
                row.alert.quota,
                kind.to_string(),
                row.alert.used_percent.to_string(),
                threshold,
                minutes,
                seconds,
                row.alert
                    .resets_at
                    .map(|at| at.to_rfc3339())
                    .unwrap_or_default(),
            ];
            for (index, field) in fields.iter().enumerate() {
                if index > 0 {
                    write!(writer, ",")?;
                }
                // Quoting every field preserves commas, quotes, newlines and
                // empty values; JSON exports preserve the same typed values.
                write!(writer, "\"{}\"", field.replace('"', "\"\""))?;
            }
            writeln!(writer)?;
            Ok(())
        })?;
    }
    Ok(())
}

fn render_text(alerts: &[RecordedAlert], markdown: bool) -> String {
    let mut text = if markdown {
        "# Quota Alerts\n\n"
    } else {
        "Quota Alerts\n\n"
    }
    .to_string();
    if alerts.is_empty() {
        text.push_str("No alerts match these filters.\n");
    }
    for row in alerts {
        let message = row.alert.message();
        let message = if markdown {
            escape_markdown(&message)
        } else {
            message
        };
        let prefix = if markdown { "- " } else { "" };
        let _ = writeln!(
            text,
            "{prefix}{} #{} ({}) {message}",
            row.recorded_at.to_rfc3339(),
            row.id,
            row.origin.as_str()
        );
    }
    let _ = writeln!(text, "\n{NOTE}");
    text
}

fn escape_markdown(text: &str) -> String {
    let mut escaped = String::new();
    for character in text.chars() {
        if matches!(
            character,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::RateWindow;
    use crate::core::quota_alerts::{AlertOrigin, QuotaAlertConfig, QuotaAlerts};
    use crate::storage::HistoryStore;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn seed(store: &HistoryStore) {
        let mut payload = crate::test_utils::make_test_provider_payload("claude", "oauth");
        payload.account = Some("work,\"quoted\"\nsecond line".into());
        payload.usage.updated_at = now();
        payload.usage.primary = Some(RateWindow::new(90.0));
        payload.usage.secondary = None;
        payload.usage.tertiary = None;
        payload.usage.scoped.clear();
        payload.usage.provider_cost = None;
        payload.forecasts = None;
        let mut monitor = QuotaAlerts::new(QuotaAlertConfig {
            enabled: true,
            ..QuotaAlertConfig::default()
        });
        let mut alerts = monitor.observe(&[payload], now());
        assert_eq!(alerts.len(), 1);
        let mut forecast = alerts[0].clone();
        forecast.condition = AlertCondition::Forecast {
            within_minutes: 30,
            seconds: 900.0,
        };
        alerts.push(forecast);
        store
            .alert_history()
            .observe("fixture", AlertOrigin::Watch, now(), &[], |_| {
                Ok((
                    serde_json::from_str(r#"{"version":1,"states":[]}"#).unwrap(),
                    alerts,
                ))
            })
            .unwrap();
    }

    #[test]
    fn calendar_filters_cover_full_utc_dates_and_validate_before_io() {
        let since = parse_date("2026-11-30", false).unwrap();
        let until = parse_date("2026-11-30", true).unwrap();
        assert_eq!(since.to_rfc3339(), "2026-11-30T00:00:00+00:00");
        assert_eq!(until.to_rfc3339(), "2026-11-30T23:59:59.999999999+00:00");
        assert_eq!(
            parse_date("2026-11-30T13:00:00+01:00", false).unwrap(),
            now()
        );
        for value in ["yesterday", "2026-02-30", "2026-11-30 12:00:00"] {
            assert!(parse_date(value, false).is_err());
        }
        assert!(
            make_filter(
                &AlertFilters {
                    since: Some("2026-12-01".into()),
                    until: Some("2026-11-30".into()),
                    ..AlertFilters::default()
                },
                None
            )
            .is_err()
        );
        assert!(
            make_filter(
                &AlertFilters {
                    provider: Some("no-such-provider".into()),
                    ..AlertFilters::default()
                },
                None
            )
            .is_err()
        );
    }

    #[test]
    fn streamed_json_and_csv_preserve_conditions_and_escape_account_fields() {
        let store = HistoryStore::open_in_memory().unwrap();
        seed(&store);
        let history = store.alert_history();
        let filter = AlertFilter::default();
        let output = AlertsOutput {
            schema_version: "caut.v1",
            command: "alerts export",
            generated_at: now(),
            alerts: ExportRows {
                history: Some(&history),
                filter: &filter,
                count: 2,
            },
            count: 2,
            note: NOTE,
        };
        let mut json = Vec::new();
        write_json(&mut json, &output, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed["alerts"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["alerts"][0]["condition"]["withinMinutes"], 30);
        assert_eq!(parsed["alerts"][0]["condition"]["seconds"], 900.0);
        assert_eq!(parsed["alerts"][1]["condition"]["percent"], 85);
        assert_eq!(
            parsed["alerts"][0]["account"],
            "work,\"quoted\"\nsecond line"
        );
        let mut csv = Vec::new();
        write_csv(&mut csv, Some(&history), &filter).unwrap();
        let csv = String::from_utf8(csv).unwrap();
        assert!(csv.contains("\"work,\"\"quoted\"\"\nsecond line\""));
        assert!(csv.contains("\"forecast\",\"90\",\"\",\"30\",\"900\""));
        assert!(csv.contains("\"threshold\",\"90\",\"85\",\"\",\"\""));
        assert!(!csv.contains("scope_key"));
    }

    #[test]
    fn corrupt_selected_rows_fail_before_creating_export_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let store = HistoryStore::open(&path).unwrap();
        seed(&store);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute("UPDATE quota_alert_events SET document_version = 99", [])
            .unwrap();
        let output = directory.path().join("alerts.json");
        let args = AlertExportArgs {
            filters: AlertFilters::default(),
            export_format: ExportFormat::Json,
            output: Some(output.clone()),
            limit: None,
        };
        assert!(export(&path, &args, false).is_err());
        assert!(!output.exists());
        let absent = directory.path().join("no-database.sqlite");
        let count = with_history(&absent, |history| {
            assert!(history.is_none());
            Ok(0)
        })
        .unwrap();
        assert_eq!(count, 0);
        assert!(!absent.exists());
    }
}
