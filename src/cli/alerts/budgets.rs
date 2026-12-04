//! Read-only history of configured cost and quota budget detections.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use clap::Args;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::cli::args::OutputFormat;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::AppPaths;
use crate::storage::budget_alerts::{BudgetAlertFilter, BudgetHistory, RecordedBudgetAlert};

const NOTE: &str = "Recorded budget alerts describe cost estimates or quota evidence at detection time. \
    They are not subscription invoices, current authorizations, or notification delivery receipts.";

#[derive(Debug, Args)]
pub struct BudgetAlertArgs {
    /// Filter by provider, including aggregate budgets containing that provider
    #[arg(short, long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Exact account label recorded with a quota budget alert
    #[arg(long, value_name = "ACCOUNT")]
    pub account: Option<String>,

    /// Include detections at/after this RFC3339 timestamp or UTC calendar date
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// Include detections through this RFC3339 timestamp or complete UTC date
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,

    /// Maximum detections to display, newest first (1-1000)
    #[arg(short, long, default_value = "100", value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub limit: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BudgetAlertOutput {
    schema_version: &'static str,
    command: &'static str,
    generated_at: chrono::DateTime<Utc>,
    count: usize,
    alerts: Vec<RecordedBudgetAlert>,
    note: &'static str,
}

fn filter(args: &BudgetAlertArgs) -> Result<BudgetAlertFilter> {
    let filter = BudgetAlertFilter {
        provider: args
            .provider
            .as_deref()
            .map(Provider::from_cli_name)
            .transpose()?,
        account: args.account.clone(),
        since: args
            .since
            .as_deref()
            .map(|value| super::parse_date(value, false))
            .transpose()?,
        until: args
            .until
            .as_deref()
            .map(|value| super::parse_date(value, true))
            .transpose()?,
        limit: args.limit,
    };
    filter.validate()?;
    Ok(filter)
}

fn read(path: &Path, filter: &BudgetAlertFilter) -> Result<Vec<RecordedBudgetAlert>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| CautError::Other(anyhow::anyhow!("open budget alert history: {error}")))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| {
            CautError::Other(anyhow::anyhow!("set budget history timeout: {error}"))
        })?;
    let transaction = connection
        .transaction()
        .map_err(|error| CautError::Other(anyhow::anyhow!("read budget alert history: {error}")))?;
    BudgetHistory::new(&transaction).list(filter)
}

pub(super) fn execute(args: &BudgetAlertArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let filter = filter(args)?;
    let alerts = read(&AppPaths::new().history_db_file(), &filter)?;
    let output = BudgetAlertOutput {
        schema_version: "caut.v1",
        command: "alerts budgets",
        generated_at: Utc::now(),
        count: alerts.len(),
        alerts,
        note: NOTE,
    };
    if format == OutputFormat::Json {
        return super::write_json(&mut std::io::stdout().lock(), &output, pretty);
    }
    let markdown = format == OutputFormat::Md;
    let mut text = if markdown {
        "# Budget alert history\n\n".to_string()
    } else {
        "Budget alert history\n".to_string()
    };
    if output.alerts.is_empty() {
        text.push_str("No recorded budget alerts match these filters.\n");
    }
    for recorded in output.alerts {
        let prefix = if markdown { "- " } else { "" };
        let message = safe_text(&recorded.alert.message(), markdown);
        let _ = writeln!(
            text,
            "{prefix}{} ({}): {message}",
            recorded.detected_at.to_rfc3339(),
            recorded.origin.as_str(),
        );
    }
    let _ = writeln!(text, "\n{NOTE}");
    std::io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> BudgetAlertArgs {
        BudgetAlertArgs {
            provider: None,
            account: None,
            since: None,
            until: None,
            limit: 100,
        }
    }

    #[test]
    fn filters_validate_dates_and_accounts_before_opening_storage() {
        let selected = filter(&BudgetAlertArgs {
            provider: Some("claude".into()),
            since: Some("2026-12-04".into()),
            until: Some("2026-12-04".into()),
            ..args()
        })
        .unwrap();
        assert_eq!(selected.provider, Some(Provider::Claude));
        assert!(selected.since < selected.until);
        assert_eq!(
            selected.until.unwrap().timestamp_subsec_nanos(),
            999_999_999
        );
        for invalid in [
            BudgetAlertArgs {
                provider: Some("unknown".into()),
                ..args()
            },
            BudgetAlertArgs {
                account: Some("  ".into()),
                ..args()
            },
            BudgetAlertArgs {
                since: Some("tomorrow".into()),
                ..args()
            },
            BudgetAlertArgs {
                since: Some("2026-12-05".into()),
                until: Some("2026-12-04".into()),
                ..args()
            },
            BudgetAlertArgs { limit: 0, ..args() },
            BudgetAlertArgs {
                limit: 1001,
                ..args()
            },
        ] {
            assert!(filter(&invalid).is_err());
        }
    }

    #[test]
    fn missing_history_stays_missing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("absent").join("history.sqlite");
        let selected = filter(&args()).unwrap();
        assert_eq!(read(&path, &selected).unwrap().len(), 0);
        assert!(!path.parent().unwrap().exists());
    }
}
