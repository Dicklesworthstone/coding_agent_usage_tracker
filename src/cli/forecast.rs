//! Focused quota forecasts using the ordinary account-aware collection pipeline.

use std::fmt::Write as _;

use clap::Args;

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::core::models::{ProviderPayload, RobotOutput};
use crate::core::prediction::UsageForecast;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::safe_text;

/// Select live observations to forecast. All account and source selection rules
/// are shared with `usage`; forecasts never promote cached data to fresh evidence.
#[derive(Args, Debug)]
pub struct ForecastArgs {
    /// Provider to query (name, "both", or "all")
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Saved account label
    #[arg(long, value_name = "LABEL", conflicts_with_all = ["account_index", "all_accounts"])]
    pub account: Option<String>,

    /// Saved account index (1-based)
    #[arg(long, value_name = "N", conflicts_with = "all_accounts")]
    pub account_index: Option<usize>,

    /// Forecast every saved account of the selected providers
    #[arg(long)]
    pub all_accounts: bool,

    /// Data source (auto, web, cli, oauth, api, local)
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<String>,

    /// Timeout per provider fetch in seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<u64>,
}

impl ForecastArgs {
    fn usage_args(&self) -> UsageArgs {
        UsageArgs {
            provider: self.provider.clone(),
            account: self.account.clone(),
            account_index: self.account_index,
            all_accounts: self.all_accounts,
            source: self.source.clone(),
            timeout: self.timeout,
            ..UsageArgs::default()
        }
    }
}

/// Fetch live quota observations and display their reset-aware forecasts.
///
/// JSON preserves the usage payload contract, including observation timestamps,
/// account identity, all quota windows, and explicit cache provenance on failures.
///
/// # Errors
/// Returns an error for invalid selections, failed collection or serialization.
/// Partial results are printed before returning a nonzero failure status.
pub async fn execute(args: &ForecastArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let usage = args.usage_args();
    usage.validate()?;
    let results = super::usage::fetch_usage(&usage).await?;
    if format == OutputFormat::Json {
        let output =
            RobotOutput::with_errors("forecast", &results.payloads, results.errors.clone());
        let rendered = if pretty {
            serde_json::to_string_pretty(&output)?
        } else {
            serde_json::to_string(&output)?
        };
        println!("{rendered}");
    } else {
        print!(
            "{}",
            render_text(&results.payloads, format == OutputFormat::Md)
        );
        for error in &results.errors {
            eprintln!("{}", safe_text(error, false));
        }
    }
    if !results.errors.is_empty() {
        return Err(CautError::PartialFailure {
            failed: results.errors.len(),
        });
    }
    Ok(())
}

fn render_text(payloads: &[ProviderPayload], markdown: bool) -> String {
    let mut output = String::new();
    for payload in payloads {
        let provider = Provider::from_cli_name(&payload.provider).ok();
        let title = match provider {
            Some(provider) => provider.display_name(),
            None => payload.provider.as_str(),
        };
        let prefix = if markdown { "## " } else { "" };
        let account = payload
            .account
            .as_deref()
            .or_else(|| {
                payload
                    .usage
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.account_email.as_deref())
            })
            .map(|name| format!(" — {}", safe_text(name, markdown)))
            .unwrap_or_default();
        let _ = writeln!(output, "{prefix}{}{account}\n", safe_text(title, markdown));
        let _ = writeln!(
            output,
            "Observed: {} ({})",
            payload.usage.updated_at,
            safe_text(&payload.source, markdown),
        );
        if let Some(cache) = &payload.cache {
            let _ = writeln!(
                output,
                "Forecast unavailable: {}. Refresh live usage before relying on a forecast.\n",
                cache.label(),
            );
            continue;
        }
        let Some(forecasts) = &payload.forecasts else {
            let _ = writeln!(
                output,
                "Forecast unavailable: no supported cumulative quota observation.\n",
            );
            continue;
        };
        let _ = writeln!(output, "Forecast as of: {}\n", forecasts.forecast_as_of);
        if let Some(primary) = &forecasts.primary_forecast {
            append_forecast(
                &mut output,
                provider.map_or("Session", Provider::session_label),
                primary,
                markdown,
            );
        }
        if let Some(secondary) = &forecasts.secondary_forecast {
            append_forecast(
                &mut output,
                provider.map_or("Weekly", Provider::weekly_label),
                secondary,
                markdown,
            );
        }
        if let Some(tertiary) = &forecasts.tertiary_forecast {
            append_forecast(
                &mut output,
                provider
                    .and_then(Provider::tertiary_label)
                    .unwrap_or("Other"),
                tertiary,
                markdown,
            );
        }
        for scoped in &forecasts.scoped_forecasts {
            let label = scoped.scope.kind.as_ref().map_or_else(
                || scoped.scope.label.clone(),
                |kind| format!("{} ({kind})", scoped.scope.label),
            );
            append_forecast(&mut output, &label, &scoped.forecast, markdown);
        }
        if let Some(cost) = &forecasts.provider_cost_forecast {
            append_forecast(&mut output, "Spend cap", &cost.forecast, markdown);
            let _ = writeln!(output, "  Spend observation: {}", cost.forecast_as_of);
        }
        if let Some(error) = &forecasts.history_error {
            let _ = writeln!(
                output,
                "History unavailable: {}",
                safe_text(error, markdown)
            );
        }
        if let Some(warning) = &payload.auth_warning {
            let _ = writeln!(output, "Authentication: {}", safe_text(warning, markdown));
        }
        output.push('\n');
    }
    output
}

fn append_forecast(output: &mut String, label: &str, forecast: &UsageForecast, markdown: bool) {
    let _ = writeln!(
        output,
        "- {}: {}",
        safe_text(label, markdown),
        forecast.summary(),
    );
    if let Some(range) = &forecast.historical_range {
        let _ = writeln!(output, "  {}", range.summary());
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn account_selection_and_source_are_forwarded_without_monitoring() {
        let cli = Cli::try_parse_from([
            "caut",
            "forecast",
            "--provider",
            "claude",
            "--account",
            "work",
            "--source",
            "oauth",
            "--timeout",
            "15",
        ])
        .unwrap();
        let Some(Commands::Forecast(args)) = cli.command else {
            panic!("expected forecast command");
        };
        let usage = args.usage_args();
        assert_eq!(usage.provider.as_deref(), Some("claude"));
        assert_eq!(usage.account.as_deref(), Some("work"));
        assert_eq!(usage.source.as_deref(), Some("oauth"));
        assert_eq!(usage.timeout, Some(15));
        assert!(!usage.offline && !usage.watch && !usage.tui);
    }

    #[test]
    fn conflicting_accounts_and_offline_forecasts_are_rejected() {
        for tail in [
            vec!["--account", "work", "--all-accounts"],
            vec!["--account", "work", "--account-index", "1"],
            vec!["--offline"],
            vec!["--watch"],
        ] {
            let mut args = vec!["caut", "forecast"];
            args.extend(tail);
            assert!(Cli::try_parse_from(args).is_err());
        }
    }
}
