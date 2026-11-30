//! Amp's read-only CLI usage report.
//!
//! Amp documents the command at <https://ampcode.com/docs/pricing>.
//! A redacted CLI transcript is published in <https://github.com/steipete/CodexBar/pull/2071>.

use std::sync::LazyLock;

use regex::Regex;

use crate::core::cli_runner::run_command_with_env;
use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{CreditBalance, ProviderIdentity, RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};

const STRATEGY: &str = "amp-cli";

/// Currency amounts accept either plain digits or correctly grouped thousands.
static MONEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\$(?P<usd>(?:[0-9]+|[0-9]{1,3}(?:,[0-9]{3})+)(?:\.[0-9]+)?) remaining(?:\s|$)")
        .expect("valid Amp balance expression")
});

/// Create the fetch plan for Amp.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Amp,
        vec![FetchStrategy {
            id: STRATEGY,
            kind: FetchKind::Cli,
            is_available: |_| which::which("amp").is_ok(),
            should_fallback: |_| false,
        }],
    )
}

/// Query the active CLI login or a selected Amp API key.
///
/// # Errors
/// Returns an error if the CLI is unavailable, cannot authenticate, or does
/// not return a recognized quota or credit balance.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != STRATEGY {
        return Err(super::unknown_strategy(Provider::Amp, strategy_id));
    }
    let mut environment = vec![("NO_COLOR", "1")];
    if let Some(key) = ctx.account_token() {
        environment.push(("AMP_API_KEY", key));
    }
    let output = run_command_with_env(
        "amp",
        &["usage"],
        Provider::Amp.default_timeout(),
        &environment,
    )
    .await?;
    if !output.success() {
        let diagnostic = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
        if [
            "amp login",
            "not logged in",
            "not signed in",
            "unauthorized",
        ]
        .iter()
        .any(|marker| diagnostic.contains(marker))
        {
            return Err(CautError::AuthInvalid {
                provider: "amp".to_string(),
                reason: "Run 'amp login' or supply a valid Amp API key.".to_string(),
            });
        }
        return Err(CautError::FetchFailed {
            provider: "amp".to_string(),
            reason: format!("amp usage exited with status {}", output.exit_code),
        });
    }
    parse_usage(&output.stdout)
}

fn parse_usage(text: &str) -> Result<UsageSnapshot> {
    let mut snapshot = UsageSnapshot::empty();
    for line in text.lines().map(str::trim) {
        if let Some(account) = line.strip_prefix("Signed in as ") {
            if let Some(email) = account
                .split_whitespace()
                .next()
                .filter(|s| s.contains('@'))
            {
                snapshot.identity = Some(ProviderIdentity {
                    account_email: Some(email.to_string()),
                    ..ProviderIdentity::default()
                });
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("Amp Free: ") {
            if let Some((number, rest)) = value.split_once("% remaining today (resets daily)")
                && (rest.is_empty() || rest.starts_with(" - "))
                && let Ok(remaining) = number.trim().parse::<f64>()
                && (0.0..=100.0).contains(&remaining)
            {
                snapshot.primary = Some(RateWindow {
                    used_percent: 100.0 - remaining,
                    window_minutes: Some(24 * 60),
                    resets_at: None,
                    reset_description: Some("Resets daily".to_string()),
                });
            }
            continue;
        }
        let Some((scope, value)) = line.split_once(": ") else {
            continue;
        };
        if scope != "Individual credits"
            && scope
                .strip_prefix("Workspace ")
                .is_none_or(|name| name.trim().is_empty())
        {
            continue;
        }
        if let Some(captures) = MONEY.captures(value)
            && let Ok(remaining) = captures["usd"].replace(',', "").parse::<f64>()
            && remaining.is_finite()
        {
            snapshot.balances.push(CreditBalance {
                scope: scope.to_string(),
                remaining,
                currency_code: "USD".to_string(),
            });
        }
    }
    if !snapshot.has_quota() && snapshot.balances.is_empty() {
        return Err(CautError::ParseResponse(
            "amp usage returned no recognized daily quota or USD balance".to_string(),
        ));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balances_do_not_imply_a_spending_cap_or_reset_timestamp() {
        let usage = parse_usage(
            "Signed in as tester@example.org (tester)\n\
             Amp Free: 61.5% remaining today (resets daily) - https://ampcode.com/settings\n\
             Individual credits: $0.00 remaining (auto top-up disabled)\n\
             Workspace Example: $1,234.50 remaining - https://ampcode.com/settings",
        )
        .unwrap();
        let daily = usage.primary.unwrap();
        assert_eq!(daily.window_minutes, Some(1440));
        assert!(daily.resets_at.is_none());
        assert!((daily.used_percent - 38.5).abs() < f64::EPSILON);
        assert!(usage.provider_cost.is_none());
        assert_eq!(usage.balances.len(), 2);
        assert!(usage.balances[0].remaining.abs() < f64::EPSILON);
        assert_eq!(usage.balances[1].scope, "Workspace Example");
        assert!((usage.balances[1].remaining - 1234.5).abs() < f64::EPSILON);
        assert_eq!(usage.balances[1].currency_code, "USD");
        assert_eq!(
            usage.identity.unwrap().account_email.as_deref(),
            Some("tester@example.org")
        );
    }

    #[test]
    fn preserves_workspace_only_reports_and_rejects_unknown_or_invalid_metrics() {
        let usage = parse_usage("Workspace Team A: $5.25 remaining").unwrap();
        assert!(!usage.has_quota());
        assert_eq!(usage.balances.len(), 1);
        assert!(usage.primary.is_none());
        assert!(usage.provider_cost.is_none());
        for invalid in [
            "Signed in as user@example.org",
            "Amp Free: 101% remaining today (resets daily)",
            "Amp Free: NaN% remaining today (resets daily)",
            "Amp Free: $0/$10 remaining",
            "Individual credits: $1,2 remaining",
            "Workspace Team A: $20 spent",
        ] {
            assert!(parse_usage(invalid).is_err(), "{invalid}");
        }
    }
}
