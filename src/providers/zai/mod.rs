//! z.ai / GLM Coding Plan quota monitoring.
//!
//! The monitor endpoint takes a raw API key (not a Bearer header). Window
//! classification follows z.ai's `ZCode` documentation:
//! <https://github.com/zai-org/ZCode/blob/main/docs/coding-plan-quota-remaining-api.md>.
//! Credit-based plans use `CREDIT_LIMIT` with the same window encoding as
//! legacy `TOKENS_LIMIT` plans. Monthly MCP calls remain a separate allowance.

use std::time::Duration;

use reqwest::Url;
use reqwest::header::HeaderValue;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{ProviderIdentity, RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const API_BASE: &str = "https://api.z.ai";
const QUOTA_PATH: &str = "/api/monitor/usage/quota/limit";
const TOKEN_ENV_VARS: &[&str] = &["ZAI_API_KEY", "GLM_API_KEY"];

/// Create the fetch plan for z.ai.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Zai,
        vec![FetchStrategy {
            id: "zai-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_token(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

fn resolve_token(ctx: &FetchContext) -> Option<String> {
    // Preserve an explicitly selected empty credential. It must fail
    // validation instead of silently using a different account's API key.
    ctx.account_token
        .clone()
        .or_else(|| common::resolve_secret(&FetchContext::default(), Provider::Zai, TOKEN_ENV_VARS))
        .map(|token| common::strip_bearer(&token).to_string())
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let invalid_token = || CautError::AuthInvalid {
        provider: Provider::Zai.cli_name().to_string(),
        reason: "expected a non-empty z.ai API key without whitespace or control characters"
            .to_string(),
    };
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(invalid_token());
    }
    let mut header = HeaderValue::from_str(token).map_err(|_| invalid_token())?;
    header.set_sensitive(true);
    Ok(header)
}

/// Resolve the same validated local inputs for diagnostics and live usage.
pub(crate) fn request_inputs(ctx: &FetchContext) -> Result<(Url, HeaderValue)> {
    let url = quota_url(ctx)?;
    let token = resolve_token(ctx).ok_or_else(|| {
        common::missing_credential(
            Provider::Zai,
            "set ZAI_API_KEY or add a z.ai Coding Plan token account",
        )
    })?;
    let authorization = authorization_header(&token)?;
    Ok((url, authorization))
}

/// Identify the credential and endpoint actually used by the quota request.
/// Only the digest leaves this module; invalid credentials cannot recover a
/// previously cached account's observation.
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let (url, authorization) = request_inputs(ctx).ok()?;
    let material = serde_json::json!([authorization.to_str().ok()?, url.as_str()]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

fn quota_url(ctx: &FetchContext) -> Result<Url> {
    let base = ctx.api_base.as_deref().unwrap_or(API_BASE).trim();
    let invalid_base = || {
        CautError::Config(
            "z.ai api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .to_string(),
        )
    };
    let mut url = Url::parse(base).map_err(|_| invalid_base())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_base());
    }
    url.set_path(&format!("{}{QUOTA_PATH}", url.path().trim_end_matches('/')));
    Ok(url)
}

/// Run one strategy from [`fetch_plan`].
///
/// # Errors
/// Returns an error for missing credentials, rejected requests, malformed
/// quota responses, or an unknown strategy id.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "zai-api" {
        return Err(super::unknown_strategy(Provider::Zai, strategy_id));
    }
    let (url, authorization) = request_inputs(ctx)?;
    let response = common::http_client()?
        .get(url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en")
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::Zai, &error))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CautError::RateLimited {
            provider: Provider::Zai.cli_name().to_string(),
            retry_after: response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .map(Duration::from_secs),
            message: "z.ai quota API rate limit exceeded".to_string(),
        });
    }
    if !status.is_success() {
        // Error bodies may echo credentials. Preserve the HTTP status without
        // copying provider-controlled text into logs or robot responses.
        return Err(common::status_error(Provider::Zai, status, ""));
    }
    let body: Value = response.json().await.map_err(|error| {
        CautError::ParseResponse(format!("z.ai quota response is not valid JSON: {error}"))
    })?;
    parse_usage_response(&body)
}

fn parse_error(message: &str) -> CautError {
    CautError::ParseResponse(format!("z.ai: {message}"))
}

/// Decode the monitor response without guessing missing quota values.
fn parse_usage_response(body: &Value) -> Result<UsageSnapshot> {
    if let Some(code) = body.get("code") {
        let code = integer(code).ok_or_else(|| parse_error("invalid response status code"))?;
        if code != 0 && code != 200 {
            return Err(api_failure());
        }
    }
    if body
        .get("success")
        .is_some_and(|value| value != &Value::Bool(true))
        || body.get("error").is_some_and(|value| !value.is_null())
    {
        return Err(api_failure());
    }
    let data = body.get("data").unwrap_or(body);
    let limits = data
        .get("limits")
        .or_else(|| data.is_array().then_some(data))
        .and_then(Value::as_array)
        .ok_or_else(|| parse_error("quota response is missing its limits array"))?;
    let mut snapshot = UsageSnapshot::empty();
    for limit in limits {
        let Some(kind) = limit.get("type").and_then(Value::as_str) else {
            return Err(parse_error("quota entry is missing its type"));
        };
        if !matches!(kind, "TOKENS_LIMIT" | "CREDIT_LIMIT" | "TIME_LIMIT") {
            continue;
        }
        let unit = optional_integer(limit, "unit")?;
        let count = optional_integer(limit, "number")?;
        let (slot, minutes) = match (kind, unit, count) {
            ("TOKENS_LIMIT" | "CREDIT_LIMIT", Some(3), Some(5))
            | ("TOKENS_LIMIT" | "CREDIT_LIMIT", None, None) => {
                (&mut snapshot.primary, Some(5 * 60))
            }
            ("TOKENS_LIMIT" | "CREDIT_LIMIT", Some(6), count) => {
                let minutes = count
                    .unwrap_or(1)
                    .checked_mul(7 * 24 * 60)
                    .filter(|value| *value > 0)
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| parse_error("invalid weekly quota duration"))?;
                (&mut snapshot.secondary, Some(minutes))
            }
            ("TIME_LIMIT", Some(5), Some(1)) | ("TIME_LIMIT", None, None) => {
                // A calendar month is not a fixed number of minutes. Retain
                // its explicit reset timestamp instead of inventing a period.
                (&mut snapshot.tertiary, None)
            }
            _ => continue,
        };
        if slot.is_some() {
            return Err(parse_error("ambiguous duplicate quota windows"));
        }
        *slot = Some(RateWindow {
            used_percent: used_percent(limit)?,
            window_minutes: minutes,
            resets_at: limit.get("nextResetTime").and_then(common::parse_timestamp),
            reset_description: None,
        });
    }
    if !snapshot.has_quota() {
        return Err(parse_error("response contains no supported quota windows"));
    }
    snapshot.identity = Some(ProviderIdentity {
        login_method: Some(
            data.get("level")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|level| !level.is_empty())
                .unwrap_or("api")
                .to_string(),
        ),
        ..ProviderIdentity::default()
    });
    Ok(snapshot)
}

fn api_failure() -> CautError {
    CautError::ProviderApiError {
        provider: Provider::Zai.cli_name().to_string(),
        status_code: None,
        message: "quota API reported an unsuccessful response".to_string(),
    }
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn optional_integer(value: &Value, field: &str) -> Result<Option<i64>> {
    value.get(field).map_or(Ok(None), |value| {
        integer(value)
            .map(Some)
            .ok_or_else(|| parse_error("invalid quota window encoding"))
    })
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|number| number.is_finite())
}

fn used_percent(limit: &Value) -> Result<f64> {
    let percentage = limit.get("percentage").map_or_else(
        || {
            let used = limit.get("currentValue").and_then(number)?;
            let total = limit.get("usage").and_then(number)?;
            (used >= 0.0 && total > 0.0).then_some(used / total * 100.0)
        },
        number,
    );
    percentage
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.min(100.0))
        .ok_or_else(|| parse_error("quota entry has no valid used percentage or usage counts"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn assert_percent(window: &RateWindow, expected: f64) {
        assert!((window.used_percent - expected).abs() < f64::EPSILON);
    }

    fn quota(kind: &str) -> Value {
        json!({
            "code": 200,
            "success": true,
            "data": {
                "level": "pro",
                "limits": [
                    {"type": kind, "unit": 6, "number": 1, "percentage": 80,
                     "nextResetTime": 1_800_000_000_000_i64},
                    {"type": "TIME_LIMIT", "unit": 5, "number": 1,
                     "percentage": 25, "nextResetTime": "2027-02-01T00:00:00Z"},
                    {"type": kind, "unit": 3, "number": 5, "percentage": 42,
                     "nextResetTime": 1_790_000_000_000_i64}
                ]
            }
        })
    }

    #[test]
    fn credential_scope_uses_validated_request_inputs() {
        let bare = FetchContext::with_account("work", "private-zai-token");
        let first = credential_fingerprint(&bare).unwrap();
        assert_eq!(first.len(), 64);
        assert!(!first.contains("private-zai-token"));
        let prefixed = FetchContext::with_account("work", "  Bearer private-zai-token ");
        assert_eq!(
            credential_fingerprint(&prefixed).as_deref(),
            Some(first.as_str())
        );
        for token in ["", "Bearer", "private token", "invalid\0token"] {
            assert!(credential_fingerprint(&FetchContext::with_account("work", token)).is_none());
        }
        let mut other = bare.clone();
        other.account_token = Some("replacement-token".into());
        assert_ne!(credential_fingerprint(&other).unwrap(), first);
        other = bare;
        other.api_base = Some("https://example.com/api".into());
        assert_ne!(credential_fingerprint(&other).unwrap(), first);
        other.api_base = Some("https://secret@example.com".into());
        assert!(credential_fingerprint(&other).is_none());
    }

    #[test]
    fn token_and_credit_plans_keep_all_windows_independent_of_response_order() {
        for kind in ["TOKENS_LIMIT", "CREDIT_LIMIT"] {
            let usage = parse_usage_response(&quota(kind)).unwrap();
            let primary = usage.primary.unwrap();
            assert_percent(&primary, 42.0);
            assert_eq!(primary.window_minutes, Some(300));
            assert_eq!(
                primary.resets_at,
                Some(Utc.timestamp_millis_opt(1_790_000_000_000).unwrap())
            );
            let weekly = usage.secondary.unwrap();
            assert_percent(&weekly, 80.0);
            assert_eq!(weekly.window_minutes, Some(10_080));
            let mcp = usage.tertiary.unwrap();
            assert_percent(&mcp, 25.0);
            assert_eq!(mcp.window_minutes, None);
            assert_eq!(
                mcp.resets_at,
                Some(Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap())
            );
            assert_eq!(usage.identity.unwrap().plan(), Some("pro"));
        }
    }

    #[test]
    fn supports_partial_and_legacy_payloads_without_inventing_other_windows() {
        let usage = parse_usage_response(&json!({"limits": [
            {"type": "TOKENS_LIMIT", "percentage": "12.5"}
        ]}))
        .unwrap();
        assert_percent(&usage.primary.unwrap(), 12.5);
        assert!(usage.secondary.is_none());
        assert!(usage.tertiary.is_none());

        let usage = parse_usage_response(&json!({"data": [
            {"type": "CREDIT_LIMIT", "unit": 6, "number": 1,
             "currentValue": 25, "usage": 100}
        ]}))
        .unwrap();
        assert!(usage.primary.is_none());
        assert_percent(&usage.secondary.unwrap(), 25.0);
    }

    #[test]
    fn never_maps_monthly_tools_to_weekly_tokens() {
        let usage = parse_usage_response(&json!({"limits": [
            {"type": "TIME_LIMIT", "unit": 5, "number": 1, "percentage": 90}
        ]}))
        .unwrap();
        assert!(usage.primary.is_none());
        assert!(usage.secondary.is_none());
        assert_percent(&usage.tertiary.unwrap(), 90.0);
    }

    #[test]
    fn rejects_missing_invalid_and_ambiguous_quota_data() {
        for payload in [
            json!({}),
            json!({"data": {"limits": []}}),
            json!({"limits": [{"type": "UNKNOWN", "percentage": 0}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT"}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT", "percentage": -1}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT", "percentage": "NaN"}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT", "percentage": "inf"}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT", "usage": 0, "currentValue": 0}]}),
            json!({"limits": [{"type": "TOKENS_LIMIT", "unit": "bad", "percentage": 0}]}),
            json!({"limits": [
                {"type": "TOKENS_LIMIT", "percentage": 10},
                {"type": "CREDIT_LIMIT", "percentage": 20}
            ]}),
        ] {
            assert!(parse_usage_response(&payload).is_err(), "{payload}");
        }
        let usage = parse_usage_response(&json!({"limits": [
            {"type": "TOKENS_LIMIT", "percentage": 105}
        ]}))
        .unwrap();
        assert_percent(&usage.primary.unwrap(), 100.0);
    }

    #[test]
    fn api_errors_never_become_successful_idle_usage() {
        for payload in [
            json!({"code": 401, "msg": "private error body"}),
            json!({"success": false, "data": quota("TOKENS_LIMIT")["data"]}),
        ] {
            let error = parse_usage_response(&payload).unwrap_err();
            assert!(matches!(error, CautError::ProviderApiError { .. }));
            assert!(!error.to_string().contains("private error body"));
        }
    }

    #[test]
    fn selected_empty_token_never_uses_the_environment_account() {
        struct RestoreEnvironment(Option<std::ffi::OsString>);

        impl Drop for RestoreEnvironment {
            fn drop(&mut self) {
                // SAFETY: this test holds the shared environment lock until
                // after the guard restores the previous variable value.
                #[allow(unsafe_code)]
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("ZAI_API_KEY", value),
                        None => std::env::remove_var("ZAI_API_KEY"),
                    }
                }
            }
        }

        let _env = crate::test_utils::lock_env();
        let _restore = RestoreEnvironment(std::env::var_os("ZAI_API_KEY"));
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("ZAI_API_KEY", "ambient-secret");
        }
        let selected = FetchContext::with_account("selected", "  ");
        let token = resolve_token(&selected).unwrap();
        assert_eq!(token, "");
        assert!((fetch_plan().strategies[0].is_available)(&selected));
        let error = authorization_header(&token).unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(!error.to_string().contains("ambient-secret"));
        assert_eq!(
            resolve_token(&FetchContext::default()).as_deref(),
            Some("ambient-secret")
        );
    }

    #[test]
    fn authorization_is_sensitive_and_invalid_keys_are_not_echoed() {
        let header = authorization_header("selected-secret").unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header.to_str().unwrap(), "selected-secret");
        for token in ["", " ", "secret-marker\nkey", "secret-marker\0key"] {
            let error = authorization_header(token).unwrap_err();
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("secret-marker"));
        }
    }

    #[test]
    fn quota_endpoint_preserves_prefix_and_rejects_malformed_base_urls() {
        let mut ctx = FetchContext::default();
        assert_eq!(
            quota_url(&ctx).unwrap().as_str(),
            "https://api.z.ai/api/monitor/usage/quota/limit"
        );
        ctx.api_base = Some("https://proxy.example/zai/".to_string());
        assert_eq!(
            quota_url(&ctx).unwrap().as_str(),
            "https://proxy.example/zai/api/monitor/usage/quota/limit"
        );
        for base in [
            "not-a-url",
            "file:///secret-marker",
            "https://secret-marker@api.z.ai",
            "https://api.z.ai?key=secret-marker",
            "https://api.z.ai#secret-marker",
        ] {
            ctx.api_base = Some(base.to_string());
            let error = quota_url(&ctx).unwrap_err();
            assert!(matches!(error, CautError::Config(_)));
            assert!(!error.to_string().contains("secret-marker"));
        }
    }

    #[tokio::test]
    async fn invalid_selected_credentials_never_make_an_http_request() {
        let server = MockServer::start().await;
        for token in ["", "  ", "Bearer ", "BEARER\t", "secret-marker\nkey"] {
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("selected", token)
            };
            let error = fetch("zai-api", &ctx).await.unwrap_err();
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("secret-marker"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn api_pipeline_uses_selected_token_and_configured_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(QUOTA_PATH))
            .and(header("authorization", "selected-secret"))
            .and(header("accept", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(quota("CREDIT_LIMIT")))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = FetchContext {
            api_base: Some(format!("{}/", server.uri())),
            ..FetchContext::with_account("team", "Bearer selected-secret")
        };
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Zai,
            SourceMode::Api,
            &ctx,
        )
        .await;
        let usage = outcome.result.unwrap();
        assert_eq!(outcome.source_label, "api");
        assert_eq!(outcome.attempts.len(), 1);
        assert_percent(&usage.primary.unwrap(), 42.0);
        assert!(usage.identity.unwrap().account_email.is_none());
    }

    #[tokio::test]
    async fn http_errors_remain_typed_and_never_echo_the_credential() {
        for status in [401, 403, 429, 502] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(QUOTA_PATH))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "120")
                        .set_body_string("request rejected for selected-secret"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("team", "selected-secret")
            };
            let error = fetch("zai-api", &ctx).await.unwrap_err();
            assert!(!error.to_string().contains("selected-secret"));
            match status {
                401 | 403 => assert!(matches!(error, CautError::AuthInvalid { .. })),
                429 => {
                    assert!(matches!(error, CautError::RateLimited { .. }));
                    assert_eq!(error.retry_after(), Some(Duration::from_secs(120)));
                }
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
    }
}
