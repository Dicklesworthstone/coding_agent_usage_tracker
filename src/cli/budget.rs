//! Budget status and automation checks using actual local response costs.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::cli::args::{BudgetAction, BudgetArgs, OutputFormat};
use crate::core::budget_status::{
    BudgetReport, CostBudgetForecast, CostBudgetStatus, QuotaBudgetStatus, STARTER_BUDGET_CONFIG,
    build_budget_report,
};
use crate::core::provider::ProviderSelection;
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::AppPaths;

/// Render current calendar budgets or create a commented starter configuration.
///
/// # Errors
/// Returns an error for invalid configuration, initialization failures, or an
/// unsuccessful --check. Reports are printed before a check failure is returned.
pub fn execute(args: &BudgetArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let path = args.config.clone().unwrap_or_else(default_config_path);
    if matches!(args.action, Some(BudgetAction::Init)) {
        if args.check || args.provider.is_some() {
            return Err(CautError::Config(
                "budget init cannot be combined with --check or --provider".into(),
            ));
        }
        initialize(&path)?;
        match format {
            OutputFormat::Json => {
                let output = serde_json::json!({
                    "schemaVersion": "caut.v1",
                    "command": "budget init",
                    "configPath": path.display().to_string(),
                    "created": true,
                    "note": "Uncomment budget limits, set your thresholds, then run caut budget."
                });
                print_json(&output, pretty)?;
            }
            OutputFormat::Human | OutputFormat::Md => {
                println!(
                    "Created {}\nUncomment budget limits, set your thresholds, then run caut budget.",
                    safe_text(&path.display().to_string(), format == OutputFormat::Md)
                );
            }
        }
        return Ok(());
    }

    if args.config.is_some() && !path.try_exists()? {
        return Err(CautError::Config(format!(
            "Budget configuration {} does not exist; create it with caut budget init --config PATH",
            path.display()
        )));
    }
    let report = status(&path, args.provider.as_deref())?;
    match format {
        OutputFormat::Json => print_json(&report, pretty)?,
        OutputFormat::Human | OutputFormat::Md => {
            print!("{}", render_report(&report, format == OutputFormat::Md));
        }
    }
    if args.check && !report.check_passes() {
        return Err(CautError::Config(
            "Budget check failed: a limit or alert threshold was reached, cost or quota coverage is incomplete, or no budgets are configured. Inspect the budget report.".into(),
        ));
    }
    Ok(())
}

pub(super) fn default_config_path() -> PathBuf {
    std::env::var_os("CAUT_BUDGETS")
        .filter(|path| !path.is_empty())
        .map_or_else(
            || AppPaths::new().config.join("budgets.toml"),
            PathBuf::from,
        )
}

pub(super) fn status(path: &Path, provider: Option<&str>) -> Result<BudgetReport> {
    let selected = provider
        .map(ProviderSelection::from_arg)
        .transpose()?
        .map(|selection| selection.providers());
    build_budget_report(path, selected.as_deref(), Utc::now())
}

fn initialize(path: &Path) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            CautError::Config(format!(
                "Cannot create budget configuration {}: {error}",
                path.display()
            ))
        })?;
    file.write_all(STARTER_BUDGET_CONFIG.as_bytes())?;
    Ok(())
}

fn print_json(value: &impl serde::Serialize, pretty: bool) -> Result<()> {
    let output = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    println!("{output}");
    Ok(())
}

fn render_report(report: &BudgetReport, markdown: bool) -> String {
    let mut output = String::new();
    let heading = if markdown { "# " } else { "" };
    let title = if report.providers.iter().any(|p| !p.quota_budgets.is_empty()) {
        "Usage budgets"
    } else {
        "Cost budgets"
    };
    let _ = writeln!(output, "{heading}{title} — {}\n", report.health.name());
    let _ = writeln!(
        output,
        "Configuration: {}",
        safe_text(&report.config_path, markdown)
    );
    let _ = writeln!(
        output,
        "Observed through: {}",
        report.generated_at.to_rfc3339()
    );
    let _ = writeln!(output, "{}\n", report.note);
    if !report.configuration_present {
        let _ = writeln!(
            output,
            "No budget configuration found. Run caut budget init, then set your dollar limits.\n"
        );
    }
    if let Some(aggregate) = &report.aggregate {
        let heading = if markdown { "## " } else { "" };
        let _ = writeln!(
            output,
            "{heading}Combined spending — {}\n",
            aggregate.health.name()
        );
        let _ = writeln!(output, "Providers: {}", aggregate.providers.join(", "));
        for budget in &aggregate.budgets {
            render_window(&mut output, budget, markdown);
        }
        for issue in &aggregate.issues {
            let _ = writeln!(output, "- Coverage: {}", safe_text(issue, markdown));
        }
        let _ = writeln!(output);
    }
    for provider in &report.providers {
        let heading = if markdown { "## " } else { "" };
        let _ = writeln!(
            output,
            "{heading}{} — {}\n",
            provider.provider,
            provider.health.name()
        );
        if provider.budgets.is_empty() && provider.quota_budgets.is_empty() {
            let _ = writeln!(output, "No dollar budgets configured.\n");
        }
        for budget in &provider.budgets {
            render_window(&mut output, budget, markdown);
        }
        for quota in &provider.quota_budgets {
            render_quota(&mut output, quota, markdown);
        }
        for issue in &provider.issues {
            let _ = writeln!(output, "- Coverage: {}", safe_text(issue, markdown));
        }
        if !provider.unsupported_limits.is_empty() {
            let _ = writeln!(
                output,
                "- Unevaluated limits: {}",
                provider.unsupported_limits.join(", ")
            );
        }
        let _ = writeln!(output);
    }
    output
}

pub(super) fn quota_summary(row: &QuotaBudgetStatus, markdown: bool) -> String {
    let account = match (&row.account_label, &row.account_id) {
        (Some(label), Some(id)) => format!(
            "{} ({})",
            safe_text(label, markdown),
            safe_text(id, markdown)
        ),
        (_, Some(id)) => safe_text(id, markdown),
        _ => "unidentified".to_string(),
    };
    let meter = safe_text(
        row.scope.as_deref().or(row.window).unwrap_or("quota"),
        markdown,
    );
    let amount = row
        .observed_used_percent
        .map_or_else(|| "unavailable".into(), |used| format!("{used:.1}%"));
    format!(
        "{account} {} {meter}: {amount} observed / {:.1}% limit — {} ({})",
        row.period.name(),
        row.limit_percent,
        row.health.name(),
        row.evidence.description()
    )
}

fn render_quota(output: &mut String, row: &QuotaBudgetStatus, markdown: bool) {
    let _ = writeln!(output, "- {}", quota_summary(row, markdown));
    if let (Some(at), Some(source)) = (row.observed_at, &row.source) {
        let _ = writeln!(
            output,
            "  Observed {} via {}",
            at.to_rfc3339(),
            safe_text(source, markdown)
        );
    }
    if let Some(reset) = row.resets_at {
        let _ = writeln!(output, "  Provider reset: {}", reset.to_rfc3339());
    }
    if let Some(threshold) = row.reached_threshold_percent {
        let _ = writeln!(
            output,
            "  Highest alert reached: {threshold}% of the configured limit"
        );
    }
}

fn render_window(output: &mut String, budget: &CostBudgetStatus, markdown: bool) {
    let amount = budget.spent_usd.map_or_else(
        || format!("at least USD {:.4} (incomplete)", budget.known_cost_usd),
        |spent| format!("USD {spent:.4}"),
    );
    let _ = writeln!(
        output,
        "- {}: {} / USD {:.2} — {}",
        budget.window.period.name(),
        amount,
        budget.limit_usd,
        budget.health.name()
    );
    if let Some(percent) = budget.percent_used {
        let _ = writeln!(output, "  Used: {percent:.1}%");
    }
    if let Some(remaining) = budget.remaining_usd {
        let _ = writeln!(output, "  Remaining: USD {remaining:.4}");
    }
    let _ = writeln!(
        output,
        "  Period: {} to {} (reset); limit source: {}",
        budget.window.start_inclusive.to_rfc3339(),
        budget.window.resets_at.to_rfc3339(),
        budget.limit_source
    );
    if let Some(forecast) = &budget.forecast {
        render_forecast(output, forecast);
    }
    if let Some(threshold) = budget.reached_threshold_percent {
        let _ = writeln!(output, "  Highest alert reached: {threshold}%");
    }
    if let (Some(percent), Some(amount)) = (budget.next_alert_percent, budget.next_alert_cost_usd) {
        let _ = writeln!(output, "  Next alert: {percent}% at USD {amount:.4}");
    }
    if !budget.unpriced_models.is_empty() {
        let models: Vec<_> = budget
            .unpriced_models
            .iter()
            .map(|model| safe_text(model, markdown))
            .collect();
        let _ = writeln!(
            output,
            "  Unpriced responses: {} ({})",
            budget.unpriced_responses,
            models.join(", ")
        );
    }
}

fn render_forecast(output: &mut String, forecast: &CostBudgetForecast) {
    let _ = writeln!(
        output,
        "  Period-average forecast: USD {:.4}/hour; USD {:.4} at reset",
        forecast.average_usd_per_hour, forecast.projected_period_cost_usd
    );
    if forecast.projected_over_limit_usd > 0.0 {
        let _ = writeln!(
            output,
            "  Projected over limit by reset: USD {:.4}",
            forecast.projected_over_limit_usd
        );
    }
    if let (Some(seconds), Some(at)) = (forecast.seconds_until_limit, forecast.estimated_limit_at) {
        let interval = if seconds >= 86_400.0 {
            format!("{:.1} days", seconds / 86_400.0)
        } else if seconds >= 3600.0 {
            format!("{:.1} hours", seconds / 3600.0)
        } else if seconds >= 60.0 {
            format!("{:.1} minutes", seconds / 60.0)
        } else {
            format!("{seconds:.1} seconds")
        };
        let _ = writeln!(
            output,
            "  Estimated limit: {} (in {interval} at the same pace)",
            at.to_rfc3339()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_is_valid_and_existing_configuration_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config").join("budgets.toml");
        initialize(&path).unwrap();
        let source = fs::read_to_string(&path).unwrap();
        crate::core::budget_status::BudgetConfiguration::parse(&source).unwrap();
        assert!(initialize(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn missing_configuration_report_explains_how_to_enable_limits() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing.toml");
        let report = build_budget_report(&path, None, Utc::now()).unwrap();
        assert!(!path.exists());
        assert!(!report.check_passes());
        for markdown in [false, true] {
            let rendered = render_report(&report, markdown);
            assert!(rendered.contains("caut budget init"));
            assert!(rendered.contains("No dollar budgets configured"));
        }
    }
}
