//! `MiniMax` M Plan and legacy Coding Plan quota usage.
//!
//! Endpoint and authentication:
//! <https://platform.minimax.io/docs/m-plan/faq>.
//! Response fields follow the `CodexBar` port target's `MiniMaxModelRemains` and
//! `MiniMaxUsageFetcher` implementations. Fields named `current_interval_usage_count`
//! and `current_weekly_usage_count` are remaining quota, not consumed quota.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Url;
use reqwest::header::HeaderValue;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

// CodexBar's current global API host. The official FAQ also exposes the
// current endpoint through www.minimax.io. Regional hosts are explicit config.
const API_BASE: &str = "https://api.minimax.io";
const TOKEN_ENV_VARS: &[&str] = &["MINIMAX_CODING_API_KEY", "MINIMAX_API_KEY"];
const CURRENT_PATH: &str = "v1/token_plan/remains";
const LEGACY_PATH: &str = "v1/api/openplatform/coding_plan/remains";

/// Create the fetch plan for `MiniMax`.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::MiniMax,
        vec![FetchStrategy {
            id: "minimax-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_token(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

fn resolve_token(ctx: &FetchContext) -> Option<String> {
    // An explicitly selected empty credential must fail validation, never
    // silently query an ambient account.
    ctx.account_token
        .clone()
        .or_else(|| {
            common::resolve_secret(&FetchContext::default(), Provider::MiniMax, TOKEN_ENV_VARS)
        })
        .map(|token| common::strip_bearer(&token).to_string())
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let invalid = || CautError::AuthInvalid {
        provider: Provider::MiniMax.cli_name().to_string(),
        reason:
            "expected a non-empty MiniMax subscription key without whitespace or control characters"
                .to_string(),
    };
    if token.is_empty()
        || token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid());
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid())?;
    header.set_sensitive(true);
    Ok(header)
}

fn usage_urls(ctx: &FetchContext) -> Result<[Url; 2]> {
    let invalid = || {
        CautError::Config(
            "MiniMax api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .to_string(),
        )
    };
    let base = ctx.api_base.as_deref().unwrap_or(API_BASE);
    let base = Url::parse(base.trim()).map_err(|_| invalid())?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok([CURRENT_PATH, LEGACY_PATH].map(|suffix| {
        let mut url = base.clone();
        url.set_path(&format!("{}/{suffix}", base.path().trim_end_matches('/')));
        url
    }))
}

/// Scope cached observations to the effective credential and both quota URLs.
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let token = resolve_token(ctx)?;
    authorization_header(&token).ok()?;
    let urls = usage_urls(ctx).ok()?;
    let material = serde_json::json!([token, urls[0].as_str(), urls[1].as_str()]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

/// Run one strategy from the `MiniMax` fetch plan.
///
/// # Errors
/// Returns typed authentication, rate-limit, transport, and API errors. Missing
/// or malformed quota data is an error; raw response bodies are never echoed.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "minimax-api" {
        return Err(super::unknown_strategy(Provider::MiniMax, strategy_id));
    }
    let token = resolve_token(ctx).ok_or_else(|| {
        common::missing_credential(
            Provider::MiniMax,
            "set MINIMAX_CODING_API_KEY or add a MiniMax subscription token account",
        )
    })?;
    let authorization = authorization_header(&token)?;
    let urls = usage_urls(ctx)?;
    let client = common::http_client()?;
    for (index, url) in urls.into_iter().enumerate() {
        let response = client
            .get(url)
            .header(reqwest::header::AUTHORIZATION, authorization.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .send()
            .await
            .map_err(|error| common::map_send_error(Provider::MiniMax, &error))?;
        let status = response.status();
        // Only a missing current route permits the same-host legacy request.
        // Authentication, rate limits and malformed data never trigger retries
        // against other regions or credentials.
        if index == 0
            && matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            )
        {
            continue;
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(CautError::RateLimited {
                provider: Provider::MiniMax.cli_name().to_string(),
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(retry_after),
                message: "MiniMax usage API rate limit exceeded".to_string(),
            });
        }
        if !status.is_success() {
            return Err(common::status_error(Provider::MiniMax, status, ""));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|_| parse_error("usage response is not valid JSON"))?;
        return parse_usage_response(&body, Utc::now());
    }
    Err(parse_error("no quota endpoint was available"))
}

fn retry_after(value: &str) -> Option<Duration> {
    value
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            let reset = DateTime::parse_from_rfc2822(value).ok()?;
            Some(
                (reset.with_timezone(&Utc) - Utc::now())
                    .to_std()
                    .unwrap_or_default(),
            )
        })
}

fn parse_error(message: &str) -> CautError {
    CautError::ParseResponse(format!("MiniMax: {message}"))
}

fn integer_field(value: &Value, key: &str) -> Result<Option<i64>> {
    let Some(value) = value.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| parse_error(&format!("invalid {key}")))
}

fn check_api_status(value: &Value) -> Result<()> {
    let Some(base) = value.get("base_resp").filter(|base| !base.is_null()) else {
        return Ok(());
    };
    let code = integer_field(base, "status_code")?
        .ok_or_else(|| parse_error("missing API status code"))?;
    match code {
        0 => Ok(()),
        1004 | 2049 | 2057 => Err(CautError::AuthInvalid {
            provider: Provider::MiniMax.cli_name().to_string(),
            reason: "usage API rejected the credential; use an active MiniMax subscription key for the configured region"
                .to_string(),
        }),
        1002 | 1045 => Err(CautError::RateLimited {
            provider: Provider::MiniMax.cli_name().to_string(),
            retry_after: None,
            message: format!("MiniMax usage API rate limit exceeded (code {code})"),
        }),
        // Official error documentation says 2062 can also mean no active
        // subscription when querying usage. Do not mask it with stale fallback.
        2062 => Err(CautError::ProviderApiError {
            provider: Provider::MiniMax.cli_name().to_string(),
            status_code: None,
            message: "usage API reported a rate limit or no active M Plan subscription (code 2062)"
                .to_string(),
        }),
        _ => Err(CautError::ProviderApiError {
            provider: Provider::MiniMax.cli_name().to_string(),
            status_code: None,
            message: format!("usage API reported an unsuccessful response (code {code})"),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    Interval,
    Weekly,
}

impl WindowKind {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Interval => "current_interval",
            Self::Weekly => "current_weekly",
        }
    }

    const fn time_keys(self) -> (&'static str, &'static str) {
        match self {
            Self::Interval => ("start_time", "end_time"),
            Self::Weekly => ("weekly_start_time", "weekly_end_time"),
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Weekly => "weekly",
        }
    }
}

struct ModelWindow {
    model: String,
    kind: WindowKind,
    window: RateWindow,
}

fn number_field(value: &Value, key: &str, percent: bool) -> Result<Option<f64>> {
    let Some(value) = value.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let number = value.as_f64().or_else(|| {
        let text = value.as_str()?.trim();
        let text = if percent {
            text.strip_suffix('%').unwrap_or(text).trim()
        } else {
            text
        };
        text.parse().ok()
    });
    number
        .filter(|number| number.is_finite() && *number >= 0.0)
        .map(Some)
        .ok_or_else(|| parse_error(&format!("invalid {key}")))
}

fn text_model(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "general" || lower.contains("minimax-m") || lower.starts_with("m2.")
}

fn quota_percent(row: &Value, kind: WindowKind) -> Result<Option<f64>> {
    let prefix = kind.prefix();
    if let Some(remaining) = number_field(row, &format!("{prefix}_remaining_percent"), true)? {
        if remaining > 100.0 {
            return Err(parse_error("remaining percentage exceeds 100"));
        }
        return Ok(Some(100.0 - remaining));
    }
    if let Some(used) = number_field(row, &format!("{prefix}_used_percent"), true)? {
        let total = number_field(row, &format!("{prefix}_total_percent"), true)?
            .filter(|total| *total > 0.0)
            .unwrap_or(100.0);
        let percent = used / total * 100.0;
        if !percent.is_finite() {
            return Err(parse_error("invalid normalized usage percentage"));
        }
        return Ok(Some(percent.clamp(0.0, 100.0)));
    }
    let total = number_field(row, &format!("{prefix}_total_count"), false)?;
    let remaining = number_field(row, &format!("{prefix}_usage_count"), false)?;
    match (total, remaining) {
        (Some(total), Some(remaining)) if total > 0.0 && remaining <= total => {
            Ok(Some((1.0 - remaining / total) * 100.0))
        }
        (Some(total), Some(remaining)) if remaining > total => {
            Err(parse_error("remaining quota exceeds its total"))
        }
        _ => Ok(None),
    }
}

fn quota_window(
    row: &Value,
    model: &str,
    kind: WindowKind,
    now: DateTime<Utc>,
) -> Result<Option<RateWindow>> {
    let Some(used_percent) = quota_percent(row, kind)? else {
        return Ok(None);
    };
    let status_three = integer_field(row, &format!("{}_status", kind.prefix()))? == Some(3);
    let is_web_percent =
        number_field(row, &format!("{}_used_percent", kind.prefix()), true)?.is_some();
    let unlimited = status_three
        && text_model(model)
        && (is_web_percent || (kind == WindowKind::Weekly && used_percent <= 0.0));
    if unlimited {
        return Ok(Some(RateWindow {
            used_percent: 0.0,
            window_minutes: None,
            resets_at: None,
            reset_description: Some("Unlimited".to_string()),
        }));
    }
    // The client marks excluded service lanes with status 3 and empty quota.
    if status_three
        && used_percent <= 0.0
        && number_field(row, &format!("{}_total_count", kind.prefix()), false)?.unwrap_or_default()
            <= 0.0
        && number_field(row, &format!("{}_usage_count", kind.prefix()), false)?.unwrap_or_default()
            <= 0.0
    {
        return Ok(None);
    }

    let (start_key, end_key) = kind.time_keys();
    let start = row
        .get(start_key)
        .and_then(common::parse_timestamp)
        .filter(|time| time.timestamp() > 0);
    let end = row
        .get(end_key)
        .and_then(common::parse_timestamp)
        .filter(|time| time.timestamp() > 0);
    let measured_minutes = start.zip(end).and_then(|(start, end)| {
        i32::try_from((end - start).num_minutes())
            .ok()
            .filter(|minutes| *minutes > 0)
    });
    let known_minutes = match kind {
        WindowKind::Interval if text_model(model) => Some(300),
        WindowKind::Weekly => Some(10_080),
        WindowKind::Interval => None,
    };
    Ok(Some(RateWindow {
        used_percent,
        window_minutes: measured_minutes.or(known_minutes),
        resets_at: end.filter(|time| *time > now),
        // Absolute end timestamps are unambiguous. Relative remains_time has
        // varied between seconds and milliseconds; do not guess its unit.
        reset_description: None,
    }))
}

fn preferred_window(windows: &[ModelWindow], kind: WindowKind) -> Option<usize> {
    windows
        .iter()
        .enumerate()
        .filter(|(_, quota)| quota.kind == kind && text_model(&quota.model))
        .max_by(|(_, left), (_, right)| {
            left.model
                .eq_ignore_ascii_case("general")
                .cmp(&right.model.eq_ignore_ascii_case("general"))
                .then_with(|| {
                    left.window
                        .used_percent
                        .total_cmp(&right.window.used_percent)
                })
        })
        .map(|(index, _)| index)
}

/// Only text-model quotas can be copied into the numbered summary slots.
pub(crate) fn is_summary_scope(scope: &ScopedWindow, slot: &str) -> bool {
    let (kind, suffix) = match slot {
        "primary" => ("minimax_interval", " (interval)"),
        "secondary" => ("minimax_weekly", " (weekly)"),
        _ => return false,
    };
    scope.kind.as_deref() == Some(kind) && scope.label.strip_suffix(suffix).is_some_and(text_model)
}

fn plan_name(data: &Value) -> Option<String> {
    [
        data.get("current_subscribe_title"),
        data.get("plan_name"),
        data.get("combo_title"),
        data.get("current_plan_title"),
        data.get("current_combo_card")
            .and_then(|card| card.get("title")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(str::to_string)
}

fn parse_usage_response(body: &Value, now: DateTime<Utc>) -> Result<UsageSnapshot> {
    check_api_status(body)?;
    if body.get("error").is_some_and(|error| !error.is_null()) {
        return Err(CautError::ProviderApiError {
            provider: Provider::MiniMax.cli_name().to_string(),
            status_code: None,
            message: "usage API reported an unsuccessful response".to_string(),
        });
    }
    let data = body.get("data").unwrap_or(body);
    check_api_status(data)?;
    let rows = data
        .get("model_remains")
        .and_then(Value::as_array)
        .ok_or_else(|| parse_error("response is missing model_remains"))?;
    let mut windows = Vec::new();
    for row in rows {
        let model = row
            .get("model_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| parse_error("quota is missing a model name"))?;
        for kind in [WindowKind::Interval, WindowKind::Weekly] {
            if let Some(window) = quota_window(row, model, kind, now)? {
                windows.push(ModelWindow {
                    model: model.to_string(),
                    kind,
                    window,
                });
            }
        }
    }
    let primary = preferred_window(&windows, WindowKind::Interval);
    let secondary = preferred_window(&windows, WindowKind::Weekly);
    let mut snapshot = UsageSnapshot {
        primary: primary.map(|index| windows[index].window.clone()),
        secondary: secondary.map(|index| windows[index].window.clone()),
        updated_at: now,
        identity: Some(ProviderIdentity {
            login_method: Some(plan_name(data).unwrap_or_else(|| "api".to_string())),
            ..ProviderIdentity::default()
        }),
        ..UsageSnapshot::empty()
    };
    // The summary can promote a different model on the next poll. Retain every
    // named quota so history and forecasts never join unrelated model counters
    // or lose a model's observations whenever it becomes the displayed summary.
    for quota in windows {
        snapshot.scoped.push(ScopedWindow {
            label: format!("{} ({})", quota.model, quota.kind.label()),
            kind: Some(format!("minimax_{}", quota.kind.label())),
            severity: None,
            is_active: false,
            window: quota.window,
        });
    }
    if !snapshot.has_quota() {
        return Err(parse_error("response contains no usable quota data"));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn percent_quotas() -> Value {
        json!({
            "base_resp": {"status_code": 0, "status_msg": "success"},
            "model_remains": [{
                "model_name": "general",
                "current_interval_total_count": 0,
                "current_interval_usage_count": 0,
                "current_interval_remaining_percent": "75",
                "current_weekly_total_count": 0,
                "current_weekly_usage_count": 0,
                "current_weekly_remaining_percent": 12.5
            }]
        })
    }

    #[test]
    fn current_percent_only_quotas_do_not_turn_zero_count_placeholders_into_idle_usage() {
        let mut body = percent_quotas();
        body["current_subscribe_title"] = json!("M Plan Explore");
        let usage = parse_usage_response(&body, now()).unwrap();
        let interval = usage.primary.unwrap();
        assert!((interval.used_percent - 25.0).abs() < 1e-9);
        assert_eq!(interval.window_minutes, Some(300));
        assert!(interval.resets_at.is_none());
        let weekly = usage.secondary.unwrap();
        assert!((weekly.used_percent - 87.5).abs() < 1e-9);
        assert_eq!(weekly.window_minutes, Some(10_080));
        assert!(weekly.resets_at.is_none());
        assert_eq!(usage.updated_at, now());
        assert_eq!(usage.identity.unwrap().plan(), Some("M Plan Explore"));
    }

    #[test]
    fn legacy_counts_are_remaining_and_absolute_epoch_units_are_preserved() {
        let start = now() - chrono::Duration::hours(1);
        let end = start + chrono::Duration::hours(5);
        let weekly_end = start + chrono::Duration::days(7);
        let body = json!({"data": {
            "base_resp": {"status_code": "0"},
            "model_remains": [{
                "model_name": "MiniMax-M2.7",
                "current_interval_total_count": "1000",
                "current_interval_usage_count": "260",
                "start_time": start.timestamp(),
                "end_time": end.timestamp(),
                "current_weekly_total_count": 10000,
                "current_weekly_usage_count": 1200,
                "weekly_start_time": start.timestamp_millis(),
                "weekly_end_time": weekly_end.timestamp_millis()
            }]
        }});
        let usage = parse_usage_response(&body, now()).unwrap();
        let interval = usage.primary.unwrap();
        assert!((interval.used_percent - 74.0).abs() < 1e-9);
        assert_eq!(interval.window_minutes, Some(300));
        assert_eq!(interval.resets_at, Some(end));
        let weekly = usage.secondary.unwrap();
        assert!((weekly.used_percent - 88.0).abs() < 1e-9);
        assert_eq!(weekly.window_minutes, Some(10_080));
        assert_eq!(weekly.resets_at, Some(weekly_end));
    }

    #[test]
    fn additional_service_limits_remain_scoped_and_general_quotas_are_preferred() {
        let body = json!({"model_remains": [
            {"model_name": "speech-2.8-hd", "current_interval_total_count": 100,
             "current_interval_usage_count": 10},
            {"model_name": "MiniMax-M2.7", "current_interval_remaining_percent": 2},
            {"model_name": "general", "current_interval_remaining_percent": 75,
             "current_weekly_remaining_percent": 60},
            {"model_name": "image-01", "current_weekly_remaining_percent": 40}
        ]});
        let usage = parse_usage_response(&body, now()).unwrap();
        assert!((usage.primary.as_ref().unwrap().used_percent - 25.0).abs() < 1e-9);
        assert!((usage.secondary.as_ref().unwrap().used_percent - 40.0).abs() < 1e-9);
        assert_eq!(usage.scoped.len(), 5);
        for (label, window) in [
            ("general (interval)", usage.primary.as_ref().unwrap()),
            ("general (weekly)", usage.secondary.as_ref().unwrap()),
        ] {
            assert_eq!(
                usage
                    .scoped
                    .iter()
                    .find(|scope| scope.label == label)
                    .unwrap()
                    .window,
                *window
            );
        }
        let speech = usage
            .scoped
            .iter()
            .find(|quota| quota.label.starts_with("speech"))
            .unwrap();
        assert!((speech.window.used_percent - 90.0).abs() < 1e-9);
        assert!(speech.window.window_minutes.is_none());
        assert!((usage.worst_scoped().unwrap().window.used_percent - 98.0).abs() < 1e-9);
    }

    #[test]
    fn partial_windows_and_unknown_timing_do_not_fabricate_other_allowances() {
        let body = json!({"model_remains": [{
            "model_name": "general",
            "current_weekly_remaining_percent": 0,
            "weekly_end_time": "not-a-date",
            "weekly_remains_time": 500
        }]});
        let usage = parse_usage_response(&body, now()).unwrap();
        assert!(usage.primary.is_none());
        let weekly = usage.secondary.unwrap();
        assert!((weekly.used_percent - 100.0).abs() < 1e-9);
        assert!(weekly.resets_at.is_none());
    }

    #[test]
    fn boosted_percent_denominators_and_explicit_unlimited_lanes_are_distinct() {
        let body = json!({"model_remains": [
            {"model_name": "general", "current_interval_used_percent": "50%",
             "current_interval_total_percent": "200%",
             "current_weekly_status": 3, "current_weekly_remaining_percent": 100},
            {"model_name": "video", "current_interval_status": 3,
             "current_interval_remaining_percent": 100, "current_interval_total_count": 0,
             "current_interval_usage_count": 0}
        ]});
        let usage = parse_usage_response(&body, now()).unwrap();
        assert!((usage.primary.unwrap().used_percent - 25.0).abs() < 1e-9);
        let weekly = usage.secondary.unwrap();
        assert_eq!(weekly.reset_description.as_deref(), Some("Unlimited"));
        assert!(weekly.window_minutes.is_none() && weekly.resets_at.is_none());
        assert_eq!(usage.scoped.len(), 2);
        assert_eq!(usage.scoped[0].label, "general (interval)");
        assert_eq!(usage.scoped[1].label, "general (weekly)");
        assert_eq!(
            usage.scoped[1].window.reset_description.as_deref(),
            Some("Unlimited")
        );
    }

    #[test]
    fn missing_malformed_and_inconsistent_data_never_looks_like_an_idle_account() {
        for body in [
            json!({}),
            json!({"model_remains": []}),
            json!({"model_remains": {}}),
            json!({"model_remains": [{"model_name": "general"}]}),
            json!({"model_remains": [{"current_interval_remaining_percent": 50}]}),
            json!({"model_remains": [{"model_name": "general",
                "current_interval_remaining_percent": "NaN"}]}),
            json!({"model_remains": [{"model_name": "general",
                "current_interval_remaining_percent": -1}]}),
            json!({"model_remains": [{"model_name": "general",
                "current_interval_remaining_percent": 101}]}),
            json!({"model_remains": [{"model_name": "general",
                "current_interval_total_count": 100, "current_interval_usage_count": 101}]}),
            json!({"model_remains": [{"model_name": "general",
                "current_interval_total_count": 0, "current_interval_usage_count": 0}]}),
            json!({"error": "private-secret", "model_remains": percent_quotas()["model_remains"]}),
        ] {
            let error = parse_usage_response(&body, now()).unwrap_err();
            assert!(!error.to_string().contains("private-secret"));
        }
    }

    #[test]
    fn business_errors_keep_auth_and_rate_types_without_echoing_messages() {
        for code in [1004, 2049, 2057, 1002, 1045, 2062, 1008] {
            let body = json!({"base_resp": {
                "status_code": code, "status_msg": "private-secret"
            }, "model_remains": percent_quotas()["model_remains"]});
            let error = parse_usage_response(&body, now()).unwrap_err();
            assert!(!error.to_string().contains("private-secret"));
            match code {
                1004 | 2049 | 2057 => assert!(matches!(error, CautError::AuthInvalid { .. })),
                1002 | 1045 => assert!(matches!(error, CautError::RateLimited { .. })),
                _ => assert!(matches!(error, CautError::ProviderApiError { .. })),
            }
            let nested = json!({"data": body});
            assert!(parse_usage_response(&nested, now()).is_err());
        }
        let body = json!({
            "base_resp": {"status_code": 1004},
            "data": {"base_resp": {"status_code": 0},
                     "model_remains": percent_quotas()["model_remains"]}
        });
        assert!(matches!(
            parse_usage_response(&body, now()).unwrap_err(),
            CautError::AuthInvalid { .. }
        ));
    }

    #[test]
    fn credentials_and_endpoint_validation_are_secret_safe_and_cache_scoped() {
        assert!(authorization_header("secret").unwrap().is_sensitive());
        for token in [
            "",
            "secret marker",
            "private-secret\nvalue",
            "private-secret\0value",
        ] {
            assert!(
                !authorization_header(token)
                    .unwrap_err()
                    .to_string()
                    .contains("private-secret")
            );
        }
        for base in [
            "invalid",
            "file:///private-secret",
            "https://private-secret@api.minimax.io",
            "https://api.minimax.io?key=private-secret",
            "https://api.minimax.io#private-secret",
        ] {
            let ctx = FetchContext {
                api_base: Some(base.to_string()),
                ..FetchContext::default()
            };
            assert!(
                !usage_urls(&ctx)
                    .unwrap_err()
                    .to_string()
                    .contains("private-secret")
            );
        }
        let mut ctx = FetchContext {
            api_base: Some(API_BASE.to_string()),
            ..FetchContext::with_account("chosen", "secret-a")
        };
        let original = credential_fingerprint(&ctx).unwrap();
        assert!(!original.contains("secret"));
        ctx.account_token = Some("secret-b".to_string());
        assert_ne!(credential_fingerprint(&ctx).unwrap(), original);
        ctx.account_token = Some("secret-a".to_string());
        ctx.api_base = Some("https://api.minimaxi.com".to_string());
        assert_ne!(credential_fingerprint(&ctx).unwrap(), original);
        ctx.account_token = Some("Bearer ".to_string());
        assert!(credential_fingerprint(&ctx).is_none());
    }

    #[tokio::test]
    async fn pipeline_uses_selected_credentials_and_preserves_endpoint_prefixes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/token_plan/remains"))
            .and(header("authorization", "Bearer chosen-secret"))
            .and(header("accept", "application/json"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(percent_quotas()))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = FetchContext {
            api_base: Some(format!("{}/proxy/", server.uri())),
            ..FetchContext::with_account("chosen", "bearer chosen-secret")
        };
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::MiniMax,
            SourceMode::Api,
            &ctx,
        )
        .await;
        assert_eq!(outcome.source_label, "api");
        let usage = outcome.result.unwrap();
        assert!((usage.primary.unwrap().used_percent - 25.0).abs() < 1e-9);
        assert!(usage.identity.unwrap().account_email.is_none());
    }

    #[tokio::test]
    async fn missing_current_route_retries_legacy_on_the_same_configured_host_only() {
        for status in [404, 405] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/prefix/v1/token_plan/remains"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/prefix/v1/api/openplatform/coding_plan/remains"))
                .and(header("authorization", "Bearer selected-secret"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "model_remains": [{"model_name": "MiniMax-M2.7",
                        "current_interval_total_count": 100,
                        "current_interval_usage_count": 20}]
                })))
                .expect(1)
                .mount(&server)
                .await;
            let ctx = FetchContext {
                api_base: Some(format!("{}/prefix", server.uri())),
                ..FetchContext::with_account("chosen", "selected-secret")
            };
            let usage = fetch("minimax-api", &ctx).await.unwrap();
            assert!((usage.primary.unwrap().used_percent - 80.0).abs() < 1e-9);
        }
    }

    #[tokio::test]
    async fn invalid_selected_tokens_fail_before_network_without_ambient_fallback() {
        let server = MockServer::start().await;
        for token in ["", "  ", "Bearer ", "BEARER\t", "private-secret\nvalue"] {
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("selected", token)
            };
            assert!((fetch_plan().strategies[0].is_available)(&ctx));
            let error = fetch("minimax-api", &ctx).await.unwrap_err();
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("private-secret"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn http_errors_keep_types_retry_after_and_do_not_trigger_legacy_fallback() {
        for status in [401, 403, 429, 502] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/token_plan/remains"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "90")
                        .set_body_string("chosen-secret"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("selected", "chosen-secret")
            };
            let error = fetch("minimax-api", &ctx).await.unwrap_err();
            assert!(!error.to_string().contains("chosen-secret"));
            match status {
                401 | 403 => assert!(matches!(error, CautError::AuthInvalid { .. })),
                429 => assert_eq!(error.retry_after(), Some(Duration::from_secs(90))),
                _ => assert!(matches!(
                    error,
                    CautError::ProviderApiError {
                        status_code: Some(502),
                        ..
                    }
                )),
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn malformed_success_is_an_error_without_legacy_retry() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/token_plan/remains"))
            .respond_with(ResponseTemplate::new(200).set_body_string("private-secret"))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("selected", "chosen")
        };
        let error = fetch("minimax-api", &ctx).await.unwrap_err();
        assert!(matches!(error, CautError::ParseResponse(_)));
        assert!(!error.to_string().contains("private-secret"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
