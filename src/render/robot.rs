//! Robot-mode output (JSON and Markdown).
//!
//! Provides stable, token-efficient output for AI agents.

use crate::core::models::{CostDailyEntry, CostPayload, ProviderPayload, RobotOutput};
use crate::core::provider::Provider;
use crate::error::Result;
use std::fmt::Write;

/// Render any `RobotOutput` as JSON.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn render_json<T: serde::Serialize>(output: &T) -> Result<String> {
    Ok(serde_json::to_string(output)?)
}

/// Render any `RobotOutput` as pretty JSON.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn render_json_pretty<T: serde::Serialize>(output: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(output)?)
}

/// Render usage as JSON (legacy).
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn render_usage_json(results: &[ProviderPayload], pretty: bool) -> Result<String> {
    let output = RobotOutput::usage(results.to_vec(), vec![]);

    if pretty {
        render_json_pretty(&output)
    } else {
        render_json(&output)
    }
}

/// Render usage as Markdown.
///
/// # Errors
/// Returns an error if formatting fails (infallible in practice).
pub fn render_markdown_usage(results: &[ProviderPayload]) -> Result<String> {
    render_usage_md(results)
}

/// Render usage as Markdown (legacy).
///
/// # Errors
/// Returns an error if formatting fails (infallible in practice).
pub fn render_usage_md(results: &[ProviderPayload]) -> Result<String> {
    let mut output = String::new();

    for payload in results {
        let _ = writeln!(output, "## {} ({})", payload.provider, payload.source);

        if let Some(cache) = &payload.cache {
            let _ = writeln!(output, "- cache: {} ({})", cache.label(), cache.reason);
            let _ = writeln!(output, "- observed_at: {}", payload.usage.updated_at);
        }

        if let Some(allowed) = payload.usage.ordinary_usage_allowed {
            let _ = writeln!(output, "- ordinary_usage_allowed: {allowed}");
        }
        if let Some(primary) = &payload.usage.primary {
            let _ = writeln!(
                output,
                "- session_left: {:.0}%",
                primary.remaining_percent()
            );
            if let Some(resets_at) = &primary.resets_at {
                let _ = writeln!(output, "- resets_session: {resets_at}");
            }
        }

        if let Some(secondary) = &payload.usage.secondary {
            let _ = writeln!(
                output,
                "- weekly_left: {:.0}%",
                secondary.remaining_percent()
            );
            if let Some(resets_at) = &secondary.resets_at {
                let _ = writeln!(output, "- resets_weekly: {resets_at}");
            }
        }

        if let Some(tertiary) = &payload.usage.tertiary {
            let label = Provider::from_cli_name(&payload.provider)
                .ok()
                .and_then(Provider::tertiary_label)
                .unwrap_or("tertiary");
            let _ = writeln!(
                output,
                "- tertiary_left[{label}]: {:.0}%",
                tertiary.remaining_percent()
            );
            if let Some(resets_at) = &tertiary.resets_at {
                let _ = writeln!(output, "- resets_tertiary: {resets_at}");
            }
        }

        if let Some(cost) = &payload.usage.provider_cost {
            let mut line = format!("- cost_used: {:.2} {}", cost.used, cost.currency_code);
            if cost.limit > 0.0 {
                let _ = write!(line, " of {:.2}", cost.limit);
            }
            if let Some(period) = &cost.period {
                let _ = write!(line, " ({period})");
            }
            let _ = writeln!(output, "{line}");
            if let Some(resets_at) = &cost.resets_at {
                let _ = writeln!(output, "- resets_cost: {resets_at}");
            }
        }

        if let Some(account) = &payload.account {
            let _ = writeln!(output, "- account: {account}");
        }
        if let Some(plan) = payload
            .usage
            .identity
            .as_ref()
            .and_then(|i| i.login_method.as_deref())
        {
            let _ = writeln!(output, "- plan: {plan}");
        }

        // Model-scoped quotas: one of these can be spent while session and
        // weekly still read as idle (issue #11).
        for scoped in &payload.usage.scoped {
            let _ = writeln!(
                output,
                "- scoped_left[{}]: {:.0}%",
                scoped.label,
                scoped.window.remaining_percent()
            );
            if let Some(resets_at) = &scoped.window.resets_at {
                let _ = writeln!(output, "- resets_scoped[{}]: {resets_at}", scoped.label);
            }
        }

        for balance in &payload.usage.balances {
            let _ = writeln!(
                output,
                "- balance_remaining[{}]: {:.2} {}",
                super::safe_text(&balance.scope, true),
                balance.remaining,
                super::safe_text(&balance.currency_code, true)
            );
        }

        if let Some(credits) = &payload.credits {
            let _ = writeln!(output, "- credits_left: {:.1}", credits.remaining);
        }

        if let Some(status) = &payload.status {
            let _ = writeln!(output, "- status: {:?}", status.indicator);
        }

        write_usage_forecasts(&mut output, payload);

        output.push('\n');
    }

    Ok(output)
}

fn write_usage_forecasts(output: &mut String, payload: &ProviderPayload) {
    if payload.cache.is_none()
        && let Some(forecasts) = &payload.forecasts
    {
        let _ = writeln!(output, "- forecast_as_of: {}", forecasts.forecast_as_of);
        if let Some(primary) = &forecasts.primary_forecast {
            let _ = writeln!(output, "- forecast_primary: {}", primary.summary());
            write_historical_range(output, "primary", primary);
        }
        if let Some(secondary) = &forecasts.secondary_forecast {
            let _ = writeln!(output, "- forecast_secondary: {}", secondary.summary());
            write_historical_range(output, "secondary", secondary);
        }
        if let Some(tertiary) = &forecasts.tertiary_forecast {
            let _ = writeln!(output, "- forecast_tertiary: {}", tertiary.summary());
            write_historical_range(output, "tertiary", tertiary);
        }
        for scoped in &forecasts.scoped_forecasts {
            let label = scoped.scope.kind.as_ref().map_or_else(
                || scoped.scope.label.clone(),
                |kind| format!("{} ({kind})", scoped.scope.label),
            );
            let _ = writeln!(
                output,
                "- forecast_scoped[{label}]: {}",
                scoped.forecast.summary()
            );
            write_historical_range(output, &format!("scoped[{label}]"), &scoped.forecast);
        }
        if let Some(cost) = &forecasts.provider_cost_forecast {
            let _ = writeln!(output, "- forecast_spend_cap: {}", cost.forecast.summary());
            let _ = writeln!(output, "- forecast_spend_as_of: {}", cost.forecast_as_of);
            write_historical_range(output, "spend_cap", &cost.forecast);
        }
        if let Some(error) = &forecasts.history_error {
            let _ = writeln!(output, "- forecast_history_error: {error}");
        }
    }
}

fn write_historical_range(
    output: &mut String,
    label: &str,
    forecast: &crate::core::prediction::UsageForecast,
) {
    if let Some(range) = &forecast.historical_range {
        let _ = writeln!(
            output,
            "- forecast_{label}_historical_range: {}",
            range.summary()
        );
    }
}

/// Render cost as JSON.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn render_cost_json(results: &[CostPayload], pretty: bool) -> Result<String> {
    let output = RobotOutput::new("cost", results);

    let json = if pretty {
        serde_json::to_string_pretty(&output)?
    } else {
        serde_json::to_string(&output)?
    };

    Ok(json)
}

/// Render cost as Markdown (public interface).
///
/// # Errors
/// Returns an error if formatting fails (infallible in practice).
pub fn render_markdown_cost(results: &[CostPayload]) -> Result<String> {
    render_cost_md(results)
}

/// Render cost as Markdown.
///
/// # Errors
/// Returns an error if formatting fails (infallible in practice).
pub fn render_cost_md(results: &[CostPayload]) -> Result<String> {
    let mut output = String::new();

    for payload in results {
        let _ = writeln!(
            output,
            "## {} Cost ({})\n",
            payload.provider, payload.source
        );

        // Summary section
        output.push_str("### Summary\n");

        let today = payload.updated_at.date_naive().to_string();
        let today_entry = payload.daily.iter().find(|entry| entry.date == today);
        for (period, cost, tokens, unpriced, has_activity) in [
            (
                "today",
                payload.session_cost_usd,
                payload.session_tokens,
                today_entry.and_then(CostDailyEntry::unpriced_tokens),
                today_entry.is_some(),
            ),
            (
                "last_30d",
                payload.last_30_days_cost_usd,
                payload.last_30_days_tokens,
                payload
                    .totals
                    .as_ref()
                    .and_then(|totals| totals.unpriced_tokens),
                !payload.daily.is_empty(),
            ),
        ] {
            if let Some(usd) = cost {
                let _ = writeln!(output, "- {period}_cost_usd: {usd:.4}");
            }
            if let Some(tokens) = tokens {
                let _ = writeln!(output, "- {period}_tokens: {tokens}");
            }
            if let Some(tokens) = unpriced.filter(|n| *n > 0) {
                let _ = writeln!(output, "- {period}_unpriced_tokens: {tokens}");
            }
            if cost.is_none() && tokens.is_none() {
                let activity = if !payload.source_issues.is_empty() {
                    "unknown_due_to_incomplete_source"
                } else if payload.undated_usage.is_some() {
                    "unknown_due_to_undated_usage"
                } else if has_activity {
                    "activity_recorded_counts_unknown"
                } else {
                    "no_activity"
                };
                let _ = writeln!(output, "- {period}: {activity}");
            }
        }

        write_cost_coverage(&mut output, payload);

        // Totals section (if available with token breakdown)
        if let Some(totals) = &payload.totals {
            let has_token_breakdown = totals.input_tokens.is_some()
                || totals.output_tokens.is_some()
                || totals.cache_read_tokens.is_some();

            if has_token_breakdown {
                output.push_str("\n### Token Breakdown\n");
                if let Some(input) = totals.input_tokens {
                    let _ = writeln!(output, "- input_tokens: {input}");
                }
                if let Some(out) = totals.output_tokens {
                    let _ = writeln!(output, "- output_tokens: {out}");
                }
                if let Some(cache_read) = totals.cache_read_tokens {
                    let _ = writeln!(output, "- cache_read_tokens: {cache_read}");
                }
                if let Some(cache_create) = totals.cache_creation_tokens {
                    let _ = writeln!(output, "- cache_creation_tokens: {cache_create}");
                }
                if let Some(total) = totals.total_tokens {
                    let _ = writeln!(output, "- total_tokens: {total}");
                }
                if let Some(cost) = totals.total_cost {
                    let _ = writeln!(output, "- total_cost_usd: {cost:.2}");
                }
            }
        }

        // Daily breakdown (last 7 days for token efficiency)
        if !payload.daily.is_empty() {
            output.push_str("\n### Daily (last 7 days)\n");
            output.push_str("| date | tokens | known cost |\n");
            output.push_str("|------|----------|------|\n");

            for entry in payload.daily.iter().take(7) {
                let tokens = entry
                    .total_tokens
                    .map_or_else(|| "-".to_string(), |t| t.to_string());
                let cost = entry
                    .total_cost
                    .map_or_else(|| "-".to_string(), |c| format!("${c:.4}"));
                let _ = writeln!(output, "| {} | {} | {} |", entry.date, tokens, cost);
            }
            write_model_costs(&mut output, &payload.daily);
        }

        output.push('\n');
    }

    Ok(output)
}

fn write_cost_coverage(output: &mut String, payload: &CostPayload) {
    if payload.has_incomplete_source() {
        let coverage = if payload.source_issues.is_empty() {
            "dated_subtotals_only"
        } else {
            "observed_subtotals_only"
        };
        let _ = writeln!(output, "- period_coverage: {coverage}");
    }
    for issue in &payload.source_issues {
        let _ = writeln!(output, "- source_issue: {}", super::safe_text(issue, true));
    }
    if let Some(usage) = &payload.undated_usage {
        let _ = writeln!(output, "- undated_responses: {}", usage.responses);
        let _ = writeln!(output, "- undated_tokens: {}", usage.total_tokens);
        let _ = writeln!(
            output,
            "- undated_unpriced_tokens: {}",
            usage.unpriced_tokens
        );
        if let Some(usd) = usage.known_cost_usd {
            let _ = writeln!(output, "- undated_known_cost_usd: {usd:.4}");
        }
    }
}

fn write_model_costs(output: &mut String, daily: &[CostDailyEntry]) {
    let mut models = daily
        .iter()
        .take(7)
        .flat_map(|day| {
            day.model_breakdowns
                .iter()
                .flatten()
                .map(move |model| (&day.date, model))
        })
        .peekable();
    if models.peek().is_some() {
        output.push_str(
            "\n### Daily model costs\n| date | model | tokens | cost |\n|---|---|---:|---:|\n",
        );
        for (date, row) in models {
            let name = super::safe_text(&row.model_name, true);
            let cost = row.cost.map_or_else(
                || "unpriced".to_string(),
                |c| {
                    let prefix = if row.unpriced_tokens.is_some_and(|tokens| tokens > 0) {
                        "≥"
                    } else {
                        ""
                    };
                    format!("{prefix}${c:.4}")
                },
            );
            let _ = writeln!(
                output,
                "| {date} | {name} | {} | {cost} |",
                row.total_tokens
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::RobotOutput;
    use crate::test_utils::{
        make_test_cost_payload, make_test_cost_payload_minimal, make_test_provider_payload,
        make_test_provider_payload_minimal, make_test_usage_snapshot_with_tertiary,
    };
    use crate::{assert_contains, assert_json_valid, assert_not_contains};

    // =========================================================================
    // RobotOutput Envelope Tests
    // =========================================================================

    #[test]
    fn usage_json_has_schema_version() {
        let mut payload = make_test_provider_payload_minimal("codex", "openai-web");
        payload.version = Some("0.6.0".to_string());

        let json = render_usage_json(&[payload], false).unwrap();
        assert_json_valid!(&json);
        assert_contains!(&json, "caut.v1");
    }

    #[test]
    fn envelope_has_generated_at_timestamp() {
        let payload = make_test_provider_payload_minimal("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        // Check generatedAt exists and is valid ISO 8601 timestamp (camelCase due to serde rename)
        let generated_at = parsed["generatedAt"].as_str().unwrap();
        assert!(generated_at.contains('T')); // ISO 8601 format
        assert!(generated_at.ends_with('Z') || generated_at.contains('+')); // UTC or timezone
    }

    #[test]
    fn envelope_has_command_field() {
        let payload = make_test_provider_payload_minimal("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["command"].as_str().unwrap(), "usage");
    }

    #[test]
    fn cost_envelope_has_command_field() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["command"].as_str().unwrap(), "cost");
    }

    #[test]
    fn envelope_has_meta_section() {
        let payload = make_test_provider_payload_minimal("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert!(parsed["meta"].is_object());
        assert!(parsed["meta"]["format"].is_string());
        assert!(parsed["meta"]["runtime"].is_string());
        assert!(parsed["meta"]["flags"].is_array());
    }

    // =========================================================================
    // Provider Serialization Tests
    // =========================================================================

    #[test]
    fn provider_payload_serializes_all_fields() {
        let payload = make_test_provider_payload("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let data = &parsed["data"][0];
        assert_eq!(data["provider"].as_str().unwrap(), "codex");
        assert_eq!(data["source"].as_str().unwrap(), "cli");
        assert!(data["account"].is_string());
        assert!(data["version"].is_string());
        assert!(data["status"].is_object());
        assert!(data["usage"].is_object());
        assert!(data["credits"].is_object()); // Codex has credits
    }

    #[test]
    fn provider_payload_omits_null_optional_fields() {
        let payload = make_test_provider_payload_minimal("claude", "oauth");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let data = &parsed["data"][0];
        // Optional fields should be null or not present
        assert!(
            data["account"].is_null()
                || !parsed["data"][0]
                    .as_object()
                    .unwrap()
                    .contains_key("account")
        );
        assert!(data["credits"].is_null());
        assert!(data["status"].is_null());
    }

    #[test]
    fn usage_snapshot_uses_camel_case_fields() {
        let payload = make_test_provider_payload("claude", "oauth");

        let json = render_usage_json(&[payload], true).unwrap();

        // Check for camelCase field names
        assert_contains!(&json, "\"usedPercent\"");
        assert_contains!(&json, "\"windowMinutes\"");
        assert_contains!(&json, "\"resetsAt\"");
        assert_contains!(&json, "\"resetDescription\"");
        assert_contains!(&json, "\"updatedAt\"");
    }

    #[test]
    fn credits_snapshot_uses_camel_case_fields() {
        let payload = make_test_provider_payload("codex", "cli");

        let json = render_usage_json(&[payload], true).unwrap();

        assert_contains!(&json, "\"remaining\"");
        assert_contains!(&json, "\"events\"");
        assert_contains!(&json, "\"updatedAt\"");
    }

    #[test]
    fn provider_with_tertiary_rate_window() {
        let mut payload = make_test_provider_payload("claude", "oauth");
        payload.usage = make_test_usage_snapshot_with_tertiary();

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let usage = &parsed["data"][0]["usage"];
        assert!(usage["primary"].is_object());
        assert!(usage["secondary"].is_object());
        assert!(usage["tertiary"].is_object());
    }

    // =========================================================================
    // Error Handling Tests
    // =========================================================================

    #[test]
    fn empty_errors_array_when_no_errors() {
        let payload = make_test_provider_payload_minimal("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert!(parsed["errors"].is_array());
        assert_eq!(parsed["errors"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn errors_array_populated_with_robot_output() {
        let providers: Vec<ProviderPayload> = vec![];
        let errors = vec![
            "Failed to fetch from claude: timeout".to_string(),
            "Failed to fetch from codex: auth expired".to_string(),
        ];

        let output = RobotOutput::usage(providers, errors);
        let json = serde_json::to_string(&output).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let error_array = parsed["errors"].as_array().unwrap();
        assert_eq!(error_array.len(), 2);
        assert!(error_array[0].as_str().unwrap().contains("claude"));
        assert!(error_array[1].as_str().unwrap().contains("codex"));
    }

    #[test]
    fn partial_success_with_errors() {
        // One provider succeeds, errors from others
        let providers = vec![make_test_provider_payload_minimal("codex", "cli")];
        let errors = vec!["Failed to fetch from claude: timeout".to_string()];

        let output = RobotOutput::usage(providers, errors);
        let json = serde_json::to_string(&output).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        // Should have both data and errors
        assert_eq!(parsed["data"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["errors"].as_array().unwrap().len(), 1);
    }

    // =========================================================================
    // Pretty vs Compact Tests
    // =========================================================================

    #[test]
    fn usage_json_pretty_is_valid() {
        let payload = make_test_provider_payload("codex", "cli");

        let json = render_usage_json(&[payload], true).unwrap();
        assert_json_valid!(&json);
        // Pretty JSON should have newlines
        assert_contains!(&json, "\n");
    }

    #[test]
    fn usage_json_compact_has_no_newlines() {
        let payload = make_test_provider_payload("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();
        assert_json_valid!(&json);
        // Compact JSON should not have newlines (except in string values)
        // Split on newlines and check we got one line
        assert_eq!(
            json.lines().count(),
            1,
            "Compact JSON should be a single line"
        );
    }

    #[test]
    fn cost_json_pretty_has_indentation() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], true).unwrap();
        assert_json_valid!(&json);
        assert_contains!(&json, "  "); // Has indentation
    }

    #[test]
    fn cost_json_compact_is_single_line() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();
        assert_json_valid!(&json);

        assert_eq!(json.lines().count(), 1);
    }

    // =========================================================================
    // Round-trip Serialization Tests
    // =========================================================================

    #[test]
    fn usage_json_round_trip_deserialize() {
        let payload = make_test_provider_payload("codex", "cli");

        let json = render_usage_json(&[payload], false).unwrap();

        // Should be able to deserialize back to RobotOutput
        let parsed: RobotOutput<Vec<ProviderPayload>> = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.schema_version, "caut.v1");
        assert_eq!(parsed.command, "usage");
        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.data[0].provider, "codex");
    }

    #[test]
    fn cost_json_round_trip_deserialize() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();

        let parsed: RobotOutput<Vec<CostPayload>> = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.schema_version, "caut.v1");
        assert_eq!(parsed.command, "cost");
        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.data[0].provider, "claude");
    }

    // =========================================================================
    // Multi-Provider Tests
    // =========================================================================

    #[test]
    fn multiple_providers_in_data_array() {
        let payloads = vec![
            make_test_provider_payload("codex", "cli"),
            make_test_provider_payload("claude", "oauth"),
        ];

        let json = render_usage_json(&payloads, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let data = parsed["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["provider"].as_str().unwrap(), "codex");
        assert_eq!(data[1]["provider"].as_str().unwrap(), "claude");
    }

    #[test]
    fn empty_providers_creates_empty_data_array() {
        let payloads: Vec<ProviderPayload> = vec![];

        let json = render_usage_json(&payloads, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert!(parsed["data"].is_array());
        assert_eq!(parsed["data"].as_array().unwrap().len(), 0);
    }

    // =========================================================================
    // Markdown Format Tests
    // =========================================================================

    #[test]
    fn usage_md_format() {
        let payload = make_test_provider_payload_minimal("claude", "oauth");

        let md = render_usage_md(&[payload]).unwrap();
        assert_contains!(&md, "## claude (oauth)");
        assert_contains!(&md, "session_left: 50%");
    }

    #[test]
    fn usage_md_with_secondary_window() {
        let payload = make_test_provider_payload("claude", "oauth");

        let md = render_usage_md(&[payload]).unwrap();
        assert_contains!(&md, "session_left:");
        assert_contains!(&md, "weekly_left:");
    }

    #[test]
    fn usage_md_with_credits() {
        let payload = make_test_provider_payload("codex", "cli");

        let md = render_usage_md(&[payload]).unwrap();
        assert_contains!(&md, "credits_left:");
    }

    #[test]
    fn usage_md_without_credits() {
        let payload = make_test_provider_payload("claude", "oauth");

        let md = render_usage_md(&[payload]).unwrap();
        assert_not_contains!(&md, "credits_left:");
    }

    #[test]
    fn usage_md_multiple_providers() {
        let payloads = vec![
            make_test_provider_payload("codex", "cli"),
            make_test_provider_payload("claude", "oauth"),
        ];

        let md = render_usage_md(&payloads).unwrap();
        assert_contains!(&md, "## codex (cli)");
        assert_contains!(&md, "## claude (oauth)");
    }

    #[test]
    fn cost_md_format() {
        let payload = make_test_cost_payload("claude");

        let md = render_cost_md(&[payload]).unwrap();
        assert_contains!(&md, "## claude Cost (local)");
        assert_contains!(&md, "### Summary");
        assert_contains!(&md, "today_cost_usd: 2.45");
        assert_contains!(&md, "today_tokens: 124500");
        assert_contains!(&md, "last_30d_cost_usd: 47.82");
        assert_contains!(&md, "last_30d_tokens: 2400000");
        assert_contains!(&md, "### Daily");
    }

    #[test]
    fn cost_md_with_token_breakdown() {
        let payload = make_test_cost_payload("claude");

        let md = render_cost_md(&[payload]).unwrap();
        assert_contains!(&md, "### Token Breakdown");
        assert_contains!(&md, "input_tokens:");
        assert_contains!(&md, "output_tokens:");
    }

    #[test]
    fn cost_md_minimal_no_activity() {
        let payload = make_test_cost_payload_minimal("claude");

        let md = render_cost_md(&[payload]).unwrap();
        assert_contains!(&md, "today: no_activity");
        assert_contains!(&md, "last_30d: no_activity");
    }

    #[test]
    fn cost_md_daily_table_format() {
        let payload = make_test_cost_payload("claude");

        let md = render_cost_md(&[payload]).unwrap();
        // Check markdown table formatting
        assert_contains!(&md, "| date | tokens | known cost |");
        assert_contains!(&md, "|------|----------|------|");
    }

    // =========================================================================
    // Cost JSON Tests
    // =========================================================================

    #[test]
    fn cost_json_has_schema_version() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();
        assert_json_valid!(&json);
        assert_contains!(&json, "caut.v1");
        assert_contains!(&json, "claude");
    }

    #[test]
    fn cost_json_includes_daily_entries() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let daily = &parsed["data"][0]["daily"];
        assert!(daily.is_array());
        assert_ne!(
            daily.as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
    }

    #[test]
    fn cost_json_includes_totals() {
        let payload = make_test_cost_payload("claude");

        let json = render_cost_json(&[payload], false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let totals = &parsed["data"][0]["totals"];
        assert!(totals.is_object());
        assert!(totals["inputTokens"].is_number());
        assert!(totals["outputTokens"].is_number());
    }
}
