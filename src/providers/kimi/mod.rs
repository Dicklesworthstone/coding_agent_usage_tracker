//! Kimi Code subscription quotas and monthly extra-usage spending.
//!
//! The current wire contract is defined by Moonshot's own client:
//! <https://github.com/MoonshotAI/kimi-code/blob/main/packages/oauth/src/managed-usage.ts>.
//! Ratios describe separate five-hour, weekly and monthly allowances; monthly
//! limits must not be collapsed into a fixed thirty-day window.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Url;
use reqwest::header::HeaderValue;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{
    ProviderCostSnapshot, ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const API_BASE: &str = "https://api.kimi.com/coding/v1";
const TOKEN_ENV_VARS: &[&str] = &["KIMI_CODE_API_KEY", "KIMI_API_KEY"];

/// Create the fetch plan for Kimi.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Kimi,
        vec![FetchStrategy {
            id: "kimi-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_token(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

fn resolve_token(ctx: &FetchContext) -> Option<String> {
    // A selected, invalid token must fail instead of querying an ambient account.
    ctx.account_token
        .clone()
        .or_else(|| {
            common::resolve_secret(&FetchContext::default(), Provider::Kimi, TOKEN_ENV_VARS)
        })
        .map(|token| common::strip_bearer(&token).to_string())
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let invalid = || CautError::AuthInvalid {
        provider: Provider::Kimi.cli_name().to_string(),
        reason:
            "expected a non-empty Kimi Code credential without whitespace or control characters"
                .to_string(),
    };
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid())?;
    value.set_sensitive(true);
    Ok(value)
}

fn usage_url(ctx: &FetchContext) -> Result<Url> {
    let base = ctx
        .api_base
        .clone()
        .or_else(|| common::env_secret(&["KIMI_CODE_BASE_URL"]))
        .unwrap_or_else(|| API_BASE.to_string());
    let invalid = || {
        CautError::Config(
            "Kimi api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .to_string(),
        )
    };
    let mut url = Url::parse(base.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    url.set_path(&format!("{}/usages", url.path().trim_end_matches('/')));
    Ok(url)
}

/// Scope offline observations to the exact credential and effective endpoint.
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let token = resolve_token(ctx)?;
    authorization_header(&token).ok()?;
    let url = usage_url(ctx).ok()?;
    let material = serde_json::json!([token, url.as_str()]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

/// Run one strategy from [`fetch_plan`].
///
/// # Errors
/// Returns an error for invalid credentials, HTTP failures, malformed quotas,
/// or an unknown strategy id. Provider error bodies are never echoed.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "kimi-api" {
        return Err(super::unknown_strategy(Provider::Kimi, strategy_id));
    }
    let url = usage_url(ctx)?;
    let token = resolve_token(ctx).ok_or_else(|| {
        common::missing_credential(
            Provider::Kimi,
            "set KIMI_CODE_API_KEY or add a Kimi Code token account",
        )
    })?;
    let authorization = authorization_header(&token)?;
    let response = common::http_client()?
        .get(url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::Kimi, &error))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CautError::RateLimited {
            provider: Provider::Kimi.cli_name().to_string(),
            retry_after: response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after),
            message: "Kimi usage API rate limit exceeded".to_string(),
        });
    }
    if !status.is_success() {
        return Err(common::status_error(Provider::Kimi, status, ""));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| parse_error("usage response is not valid JSON"))?;
    parse_usage_response(&body)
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
    CautError::ParseResponse(format!("Kimi: {message}"))
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn window(value: &Value, minutes: Option<i32>) -> Result<RateWindow> {
    let used = value
        .get("used_ratio")
        .and_then(number)
        .map(|ratio| ratio * 100.0)
        .filter(|percent| percent.is_finite())
        .ok_or_else(|| parse_error("quota is missing a valid used_ratio"))?;
    let resets_at = match value.get("reset_time") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.trim().is_empty() => None,
        Some(Value::String(value)) => Some(
            DateTime::parse_from_rfc3339(value)
                .map_err(|_| parse_error("invalid quota reset timestamp"))?
                .with_timezone(&Utc),
        ),
        Some(_) => return Err(parse_error("invalid quota reset timestamp")),
    };
    Ok(RateWindow {
        used_percent: used,
        window_minutes: minutes,
        resets_at,
        reset_description: None,
    })
}

/// Preserve each published allowance, including partial subscription responses.
fn parse_usage_response(body: &Value) -> Result<UsageSnapshot> {
    if body.get("error").is_some_and(|value| !value.is_null()) {
        return Err(CautError::ProviderApiError {
            provider: Provider::Kimi.cli_name().to_string(),
            status_code: None,
            message: "usage API reported an unsuccessful response".to_string(),
        });
    }
    let usages = match body.get("usages") {
        None | Some(Value::Null) => None,
        Some(Value::Object(usages)) => Some(usages),
        Some(_) => return Err(parse_error("invalid usages object")),
    };
    let mut snapshot = UsageSnapshot::empty();
    // Match the registry's labels: Kimi primary is weekly, secondary is 5h.
    for (key, slot, minutes) in [
        ("limit_7d", &mut snapshot.primary, 7 * 24 * 60),
        ("limit_5h", &mut snapshot.secondary, 5 * 60),
    ] {
        if let Some(value) = usages
            .and_then(|values| values.get(key))
            .filter(|value| !value.is_null())
        {
            *slot = Some(window(value, Some(minutes))?);
        }
    }
    for (key, label) in [
        ("limit_month_total", "Monthly total"),
        ("limit_month_code", "Monthly coding"),
    ] {
        if let Some(value) = usages
            .and_then(|values| values.get(key))
            .filter(|value| !value.is_null())
        {
            snapshot.scoped.push(ScopedWindow {
                label: label.to_string(),
                kind: Some(key.to_string()),
                severity: None,
                is_active: false,
                window: window(value, None)?,
            });
        }
    }
    snapshot.provider_cost = monthly_cost(body.get("boosterWallet"), snapshot.updated_at)?;
    if !snapshot.has_quota() {
        return Err(parse_error(
            "response contains no supported quota or spending data",
        ));
    }
    snapshot.identity = Some(ProviderIdentity {
        login_method: Some("api".to_string()),
        ..ProviderIdentity::default()
    });
    Ok(snapshot)
}

fn money(value: &Value) -> Result<(f64, &str)> {
    let amount = value
        .get("priceInCents")
        .and_then(number)
        .ok_or_else(|| parse_error("invalid monthly spending amount"))?;
    let currency = value
        .get("currency")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 3 && value.bytes().all(|byte| byte.is_ascii_uppercase()))
        .ok_or_else(|| parse_error("missing or invalid spending currency"))?;
    Ok((amount / 100.0, currency))
}

fn monthly_cost(value: Option<&Value>, now: DateTime<Utc>) -> Result<Option<ProviderCostSnapshot>> {
    let Some(wallet) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(used) = wallet.get("monthlyUsed").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let (used, currency) = money(used)?;
    let limit = match wallet.get("monthlyChargeLimitEnabled") {
        Some(Value::Bool(true)) => {
            let cap = wallet
                .get("monthlyChargeLimit")
                .ok_or_else(|| parse_error("enabled monthly spending cap is missing"))?;
            let (limit, limit_currency) = money(cap)?;
            if limit_currency != currency || limit <= 0.0 {
                return Err(parse_error("invalid or mismatched monthly spending cap"));
            }
            limit
        }
        Some(Value::Bool(false)) => 0.0,
        _ => return Ok(None), // Do not guess whether an absent cap is enabled.
    };
    Ok(Some(ProviderCostSnapshot {
        used,
        limit,
        currency_code: currency.to_string(),
        period: Some("Monthly".to_string()),
        resets_at: None,
        updated_at: now,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn quotas() -> Value {
        json!({"usages": {
            "limit_5h": {"used_ratio": "0.125", "reset_time": "2027-01-20T03:00:00+03:00"},
            "limit_7d": {"used_ratio": 0.7},
            "limit_month_total": {"used_ratio": 0.05, "reset_time": "2027-02-01T00:00:00Z"},
            "limit_month_code": {"used_ratio": 1.1}
        }})
    }

    #[test]
    fn independent_windows_preserve_ratios_resets_and_unknown_month_lengths() {
        let usage = parse_usage_response(&quotas()).unwrap();
        let primary = usage.primary.unwrap();
        assert!((primary.used_percent - 70.0).abs() < 1e-9);
        assert_eq!(primary.window_minutes, Some(10_080));
        assert!(primary.resets_at.is_none());
        let short = usage.secondary.unwrap();
        assert!((short.used_percent - 12.5).abs() < 1e-9);
        assert_eq!(short.window_minutes, Some(300));
        assert_eq!(
            short.resets_at.unwrap().to_rfc3339(),
            "2027-01-20T00:00:00+00:00"
        );
        assert_eq!(usage.scoped.len(), 2);
        assert!(
            usage
                .scoped
                .iter()
                .all(|quota| quota.window.window_minutes.is_none())
        );
        assert!(usage.scoped[1].is_exhausted());
        assert_eq!(usage.scoped[1].kind.as_deref(), Some("limit_month_code"));
        assert!(usage.identity.unwrap().account_email.is_none());
    }

    #[test]
    fn partial_monthly_quota_is_useful_without_fabricated_weekly_or_session_values() {
        let usage = parse_usage_response(&json!({"usages": {
            "limit_month_code": {"used_ratio": 0.0}, "limit_7d": null
        }}))
        .unwrap();
        assert!(usage.primary.is_none() && usage.secondary.is_none());
        assert_eq!(usage.scoped.len(), 1);
        assert!(usage.scoped[0].window.resets_at.is_none());
    }

    #[test]
    fn missing_invalid_and_error_responses_never_look_like_idle_accounts() {
        for body in [
            json!({}),
            json!({"usages": {}}),
            json!({"usages": []}),
            json!({"usages": {"future_quota": {"used_ratio": 0}}}),
            json!({"usages": {"limit_7d": {}}}),
            json!({"usages": {"limit_7d": {"used_ratio": -0.1}}}),
            json!({"usages": {"limit_7d": {"used_ratio": "NaN"}}}),
            json!({"usages": {"limit_7d": {"used_ratio": "1e308"}}}),
            json!({"usages": {"limit_7d": {"used_ratio": 0.2, "reset_time": "invalid"}}}),
            json!({"error": "private-secret", "usages": quotas()["usages"]}),
        ] {
            let error = parse_usage_response(&body).unwrap_err();
            assert!(!error.to_string().contains("private-secret"));
        }
    }

    #[test]
    fn monthly_spend_uses_money_units_and_explicit_cap_semantics() {
        let mut body = quotas();
        body["boosterWallet"] = json!({
            "monthlyUsed": {"priceInCents": "1234", "currency": "CNY"},
            "monthlyChargeLimit": {"priceInCents": 5000, "currency": "CNY"},
            "monthlyChargeLimitEnabled": true
        });
        let usage = parse_usage_response(&body).unwrap();
        let cost = usage.provider_cost.unwrap();
        assert!((cost.used - 12.34).abs() < 1e-9);
        assert!((cost.limit - 50.0).abs() < 1e-9);
        assert_eq!(cost.currency_code, "CNY");
        assert_eq!(cost.updated_at, usage.updated_at);
        assert!(cost.resets_at.is_none());
        body["boosterWallet"]["monthlyChargeLimitEnabled"] = json!(false);
        let cost = parse_usage_response(&body).unwrap().provider_cost.unwrap();
        assert!(cost.used_percent().is_none());
        let wallet_only = parse_usage_response(&json!({
            "boosterWallet": body["boosterWallet"]
        }))
        .unwrap();
        assert!(wallet_only.primary.is_none() && wallet_only.secondary.is_none());
        let wallet_cost = wallet_only.provider_cost.unwrap();
        assert!((wallet_cost.used - cost.used).abs() < 1e-9);
        assert!(wallet_cost.used_percent().is_none());
        assert_eq!(wallet_cost.currency_code, cost.currency_code);
        body["boosterWallet"]["monthlyChargeLimitEnabled"] = json!(true);
        body["boosterWallet"]["monthlyChargeLimit"]["currency"] = json!("USD");
        assert!(parse_usage_response(&body).is_err());
        body["boosterWallet"]["monthlyChargeLimitEnabled"] = Value::Null;
        assert!(parse_usage_response(&body).unwrap().provider_cost.is_none());
    }

    #[test]
    fn sensitive_credentials_and_endpoints_are_validated_without_echoing_secrets() {
        assert!(authorization_header("secret").unwrap().is_sensitive());
        for key in [
            "",
            "secret marker",
            "secret-marker\nvalue",
            "secret-marker\0value",
        ] {
            let error = authorization_header(key).unwrap_err();
            assert!(!error.to_string().contains("secret-marker"));
        }
        for base in [
            "invalid",
            "file:///secret-marker",
            "https://secret-marker@api.kimi.com",
            "https://api.kimi.com?key=secret-marker",
            "https://api.kimi.com#secret-marker",
        ] {
            let ctx = FetchContext {
                api_base: Some(base.to_string()),
                ..FetchContext::default()
            };
            assert!(
                !usage_url(&ctx)
                    .unwrap_err()
                    .to_string()
                    .contains("secret-marker")
            );
        }
        let mut ctx = FetchContext {
            api_base: Some(API_BASE.to_string()),
            ..FetchContext::with_account("a", "secret-a")
        };
        let original = credential_fingerprint(&ctx).unwrap();
        assert!(!original.contains("secret"));
        ctx.account_token = Some("secret-b".to_string());
        assert_ne!(credential_fingerprint(&ctx).unwrap(), original);
        ctx.account_token = Some("secret-a".to_string());
        ctx.api_base = Some("https://api.kimi.ai/coding/v1".to_string());
        assert_ne!(credential_fingerprint(&ctx).unwrap(), original);
        ctx.account_token = Some("Bearer ".to_string());
        assert!(credential_fingerprint(&ctx).is_none());
    }

    #[tokio::test]
    async fn pipeline_queries_selected_account_and_preserves_configured_endpoint_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/coding/v1/usages"))
            .and(header("authorization", "Bearer chosen-secret"))
            .and(header("accept", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(quotas()))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = FetchContext {
            api_base: Some(format!("{}/coding/v1/", server.uri())),
            ..FetchContext::with_account("chosen", "bearer chosen-secret")
        };
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Kimi,
            SourceMode::Api,
            &ctx,
        )
        .await;
        let usage = outcome.result.unwrap();
        assert_eq!(outcome.source_label, "api");
        assert_eq!(usage.scoped.len(), 2);
        assert!(usage.identity.unwrap().account_email.is_none());
    }

    #[tokio::test]
    async fn invalid_explicit_tokens_fail_before_network_and_never_fall_back() {
        let server = MockServer::start().await;
        for token in ["", "  ", "Bearer ", "BEARER\t", "secret-marker\nkey"] {
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("selected", token)
            };
            assert!((fetch_plan().strategies[0].is_available)(&ctx));
            let error = fetch("kimi-api", &ctx).await.unwrap_err();
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("secret-marker"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failures_retain_auth_and_retry_types_without_provider_error_bodies() {
        for status in [401, 403, 429, 502] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/usages"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "120")
                        .set_body_string("chosen-secret"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("selected", "chosen-secret")
            };
            let error = fetch("kimi-api", &ctx).await.unwrap_err();
            assert!(!error.to_string().contains("chosen-secret"));
            match status {
                401 | 403 => assert!(matches!(error, CautError::AuthInvalid { .. })),
                429 => assert_eq!(error.retry_after(), Some(Duration::from_secs(120))),
                502 => assert!(matches!(
                    error,
                    CautError::ProviderApiError {
                        status_code: Some(502),
                        ..
                    }
                )),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after("invalid"), None);
    }
}
