//! Factory / Droid rate limits and prepaid extra-usage balance.
//!
//! Wire contract: <https://docs.factory.com/api-reference/organization>.
//! `GET /api/billing/limits` reports independent Standard and Droid Core
//! five-hour, seven-day and thirty-day windows. An unlimited cap is not a
//! finite quota; omitted balances are not zero balances. Only the credential
//! selected for this request is used, without reading another login's identity.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Url;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy, ProviderFetch};
use crate::core::models::{
    CreditsSnapshot, ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const API_BASE: &str = "https://api.factory.ai";
const LIMITS_PATH: &str = "/api/billing/limits";
const TOKEN_ENV_VARS: &[&str] = &["FACTORY_API_KEY", "FACTORY_BEARER_TOKEN"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DOTENV_BYTES: u64 = 64 * 1024;

/// Create the fetch plan for Factory.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Factory,
        vec![FetchStrategy {
            id: "factory-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_token(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

fn resolve_token(ctx: &FetchContext) -> Option<String> {
    // Preserve an explicitly selected empty/invalid credential. Falling back
    // from it would report a different account's quotas under the selected label.
    ctx.account_token
        .clone()
        .or_else(|| {
            common::resolve_secret(&FetchContext::default(), Provider::Factory, TOKEN_ENV_VARS)
        })
        .or_else(|| {
            common::home_dir().and_then(|home| read_dotenv_token(&home.join(".factory/.env")))
        })
        .map(|token| common::strip_bearer(&token).to_string())
}

/// Read the API key supported by Factory's CLI without executing shell input.
fn read_dotenv_token(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_DOTENV_BYTES {
        return None;
    }
    let mut content = String::new();
    let bytes_read = std::fs::File::open(path)
        .ok()?
        .take(MAX_DOTENV_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if bytes_read as u64 > MAX_DOTENV_BYTES {
        return None;
    }
    parse_dotenv_token(&content)
}

fn parse_dotenv_token(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let line = line
            .trim()
            .strip_prefix("export ")
            .unwrap_or_else(|| line.trim());
        let (key, value) = line.split_once('=')?;
        if key.trim() != "FACTORY_API_KEY" {
            return None;
        }
        let value = value.trim();
        let value = if let Some(quote) = value.chars().next().filter(|c| matches!(c, '\'' | '"')) {
            value.strip_prefix(quote)?.strip_suffix(quote)?
        } else {
            value
                .split_once(" #")
                .map_or(value, |(value, _)| value)
                .trim()
        };
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let invalid = || CautError::AuthInvalid {
        provider: Provider::Factory.cli_name().to_string(),
        reason: concat!(
            "expected a non-empty Factory API key or bearer token ",
            "without whitespace or control characters"
        )
        .to_string(),
    };
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid());
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid())?;
    header.set_sensitive(true);
    Ok(header)
}

fn limits_url(ctx: &FetchContext) -> Result<Url> {
    let invalid = || {
        CautError::Config(
            "Factory api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .to_string(),
        )
    };
    let mut url =
        Url::parse(ctx.api_base.as_deref().unwrap_or(API_BASE).trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    url.set_path(&format!(
        "{}{LIMITS_PATH}",
        url.path().trim_end_matches('/')
    ));
    Ok(url)
}

/// Scope offline observations to the exact credential and effective endpoint.
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let token = resolve_token(ctx)?;
    authorization_header(&token).ok()?;
    let url = limits_url(ctx).ok()?;
    let material = serde_json::json!([token, url.as_str()]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

/// Run one strategy from [`fetch_plan`].
///
/// # Errors
/// Returns an error for invalid credentials, unavailable subscription quotas,
/// HTTP failures, malformed quota responses, or an unknown strategy id.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<ProviderFetch> {
    if strategy_id != "factory-api" {
        return Err(super::unknown_strategy(Provider::Factory, strategy_id));
    }
    let url = limits_url(ctx)?;
    let token = resolve_token(ctx).ok_or_else(|| common::missing_credential(
        Provider::Factory,
        "set FACTORY_API_KEY or FACTORY_BEARER_TOKEN, configure ~/.factory/.env, or add a Factory token account",
    ))?;
    let authorization = authorization_header(&token)?;
    let timeout = ctx.deadline.map_or(REQUEST_TIMEOUT, |deadline| {
        REQUEST_TIMEOUT.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
    });
    if timeout.is_zero() {
        return Err(timeout_error(timeout));
    }
    // A billing RPC should never redirect. Do not forward API keys to an
    // authentication page, an alternate host, or an HTTP downgrade.
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("caut/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| CautError::Network("could not initialize Factory HTTP client".to_string()))?;
    let mut response = client
        .get(url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| request_error(&error, timeout))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CautError::RateLimited {
            provider: Provider::Factory.cli_name().to_string(),
            retry_after: response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after),
            message: "Factory billing API rate limit exceeded".to_string(),
        });
    }
    if !status.is_success() {
        // Provider-controlled bodies can echo credentials. Never include them
        // in errors, diagnostics, or the machine-readable response.
        return Err(common::status_error(Provider::Factory, status, ""));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(parse_error("billing response exceeds 1 MiB"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| request_error(&error, timeout))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(parse_error("billing response exceeds 1 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let billing: BillingResponse = serde_json::from_slice(&bytes)
        .map_err(|_| parse_error("invalid billing response JSON or fields"))?;
    parse_billing_response(billing, Utc::now())
}

fn request_error(error: &reqwest::Error, timeout: Duration) -> CautError {
    if error.is_timeout() {
        timeout_error(timeout)
    } else {
        common::map_send_error(Provider::Factory, error)
    }
}

fn timeout_error(timeout: Duration) -> CautError {
    CautError::TimeoutWithProvider {
        provider: Provider::Factory.cli_name().to_string(),
        seconds: timeout.as_secs(),
    }
}

fn retry_after(value: &str) -> Option<Duration> {
    value
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            let date = DateTime::parse_from_rfc2822(value)
                .ok()?
                .with_timezone(&Utc);
            Some((date - Utc::now()).to_std().unwrap_or_default())
        })
}

fn parse_error(message: &str) -> CautError {
    CautError::ParseResponse(format!("Factory: {message}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BillingResponse {
    uses_token_rate_limits_billing: bool,
    has_active_subscription: bool,
    limits: Option<LimitPools>,
    can_manage_overage: bool,
    extra_usage_balance_cents: Option<u64>,
}

#[derive(Deserialize)]
struct LimitPools {
    standard: LimitPool,
    // Both pools are required by the API contract. An absent pool must not
    // silently erase a binding constraint from an otherwise healthy snapshot.
    core: LimitPool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LimitPool {
    five_hour: BillingWindow,
    weekly: BillingWindow,
    monthly: BillingWindow,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BillingWindow {
    used_percent: f64,
    #[serde(deserialize_with = "required_nullable")]
    window_end: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    seconds_remaining: Option<i64>,
    #[serde(default)]
    unlimited: bool,
}

// These fields are nullable, but their omission is a malformed response.
fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

impl BillingWindow {
    fn into_window(self, minutes: i32) -> Result<Option<RateWindow>> {
        if !self.used_percent.is_finite() || !(0.0..=100.0).contains(&self.used_percent) {
            return Err(parse_error("invalid rate-limit utilization"));
        }
        if self.unlimited {
            if self.used_percent != 0.0
                || self.window_end.is_some()
                || self.seconds_remaining.is_some()
            {
                return Err(parse_error("unlimited window contains metered usage"));
            }
            return Ok(None);
        }
        if self.window_end.is_some() != self.seconds_remaining.is_some() {
            return Err(parse_error(
                "window reset fields must be present or null together",
            ));
        }
        if self.used_percent > 0.0 && self.window_end.is_none() {
            return Err(parse_error("nonzero utilization requires an active window"));
        }
        if self
            .seconds_remaining
            .is_some_and(|seconds| seconds <= 0 || seconds > i64::from(minutes) * 60)
        {
            return Err(parse_error(
                "window reset duration is outside its rolling window",
            ));
        }
        let end = self
            .window_end
            .as_deref()
            .map(|value| {
                DateTime::parse_from_rfc3339(value)
                    .map(|value| value.with_timezone(&Utc))
                    .map_err(|_| parse_error("invalid window reset timestamp"))
            })
            .transpose()?;
        Ok(Some(RateWindow {
            used_percent: self.used_percent,
            window_minutes: Some(minutes),
            // Retain the server's stable deadline. Rebuilding it from a rounded
            // secondsRemaining and our clock would drift with every poll.
            resets_at: end,
            reset_description: None,
        }))
    }
}

fn parse_billing_response(billing: BillingResponse, now: DateTime<Utc>) -> Result<ProviderFetch> {
    if billing.uses_token_rate_limits_billing != billing.limits.is_some() {
        return Err(parse_error("billing flag and quota availability disagree"));
    }
    if billing.limits.is_some() && !billing.has_active_subscription {
        return Err(parse_error(
            "rate limits reported without an active subscription",
        ));
    }
    let limits = billing.limits.ok_or_else(|| common::fetch_failed(
        Provider::Factory,
        "no rate limits are available; Factory reports quotas only for an active paid subscription",
    ))?;
    let mut usage = UsageSnapshot {
        primary: limits.standard.five_hour.into_window(5 * 60)?,
        secondary: limits.standard.weekly.into_window(7 * 24 * 60)?,
        tertiary: limits.standard.monthly.into_window(30 * 24 * 60)?,
        identity: Some(ProviderIdentity {
            login_method: Some("api".to_string()),
            ..ProviderIdentity::default()
        }),
        updated_at: now,
        ..UsageSnapshot::empty()
    };
    for (window, minutes, label, kind) in [
        (
            limits.core.five_hour,
            5 * 60,
            "Droid Core (5-hour)",
            "factory_core_5h",
        ),
        (
            limits.core.weekly,
            7 * 24 * 60,
            "Droid Core (7-day)",
            "factory_core_7d",
        ),
        (
            limits.core.monthly,
            30 * 24 * 60,
            "Droid Core (30-day)",
            "factory_core_30d",
        ),
    ] {
        if let Some(window) = window.into_window(minutes)? {
            usage.scoped.push(ScopedWindow {
                label: label.to_string(),
                kind: Some(kind.to_string()),
                severity: None,
                is_active: false,
                window,
            });
        }
    }
    // This is a remaining prepaid USD balance, never an amount spent or a
    // percentage. Ordinary members may not receive the field at all.
    let credits = billing
        .extra_usage_balance_cents
        .filter(|_| billing.can_manage_overage)
        .map(|cents| CreditsSnapshot {
            #[allow(clippy::cast_precision_loss)] // USD precision, not integer-cent arithmetic
            remaining: cents as f64 / 100.0,
            events: Vec::new(),
            updated_at: now,
        });
    Ok(ProviderFetch {
        usage,
        credits,
        captured_scope: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn window(used: f64) -> Value {
        json!({
            "usedPercent": used,
            "windowEnd": "2026-11-30T13:00:00Z",
            "secondsRemaining": 3600,
        })
    }

    fn billing() -> Value {
        json!({
            "usesTokenRateLimitsBilling": true,
            "hasActiveSubscription": true,
            "limits": {
                "standard": {
                    "fiveHour": window(25.0),
                    "weekly": window(50.0),
                    "monthly": window(75.0),
                },
                "core": {
                    "fiveHour": window(10.0),
                    "weekly": window(20.0),
                    "monthly": window(30.0),
                },
            },
            "canManageOverage": true,
            "extraUsageBalanceCents": 1234,
            "overagePreference": "droidCore",
            "extraUsageAllowed": true,
        })
    }

    fn parse(value: Value) -> Result<ProviderFetch> {
        let billing = serde_json::from_value(value)
            .map_err(|_| parse_error("invalid billing response JSON or fields"))?;
        parse_billing_response(billing, now())
    }

    fn context(server: &MockServer) -> FetchContext {
        FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("work", "fk-selected-secret")
        }
    }

    #[test]
    fn documented_windows_keep_pool_duration_reset_and_balance_semantics() {
        let fetched = parse(billing()).unwrap();
        let usage = fetched.usage;
        for (window, used, minutes) in [
            (usage.primary.as_ref().unwrap(), 25.0, 300),
            (usage.secondary.as_ref().unwrap(), 50.0, 10_080),
            (usage.tertiary.as_ref().unwrap(), 75.0, 43_200),
        ] {
            assert!((window.used_percent - used).abs() < f64::EPSILON);
            assert_eq!(window.window_minutes, Some(minutes));
            assert_eq!(window.resets_at, Some(now() + chrono::Duration::hours(1)));
        }
        assert_eq!(usage.scoped.len(), 3);
        assert_eq!(usage.scoped[0].kind.as_deref(), Some("factory_core_5h"));
        assert_eq!(usage.scoped[1].label, "Droid Core (7-day)");
        assert_eq!(usage.scoped[2].window.window_minutes, Some(43_200));
        assert!((usage.scoped[2].window.used_percent - 30.0).abs() < f64::EPSILON);
        let credits = fetched.credits.unwrap();
        assert!((credits.remaining - 12.34).abs() < 1e-9);
        assert_eq!(
            credits.events.as_slice(),
            &[] as &[crate::core::models::CreditEvent]
        );
        assert_eq!(credits.updated_at, usage.updated_at);
        assert!(
            usage.provider_cost.is_none(),
            "a prepaid balance is not spend"
        );
        let identity = usage.identity.unwrap();
        assert_eq!(identity.login_method.as_deref(), Some("api"));
        assert!(identity.account_email.is_none());
        assert!(identity.account_organization.is_none());
    }

    #[test]
    fn unavailable_or_contradictory_subscriptions_are_not_idle_quota() {
        let missing = json!({
            "usesTokenRateLimitsBilling": false,
            "hasActiveSubscription": false,
            "canManageOverage": false,
        });
        let error = parse(missing).unwrap_err();
        assert!(error.to_string().contains("active paid subscription"));
        let mut value = billing();
        value["hasActiveSubscription"] = json!(false);
        assert!(parse(value).is_err());
        let mut value = billing();
        value["usesTokenRateLimitsBilling"] = json!(false);
        assert!(parse(value).is_err());
        let mut value = billing();
        value["limits"] = Value::Null;
        assert!(parse(value).is_err());
    }

    #[test]
    fn unlimited_windows_are_not_synthetic_metered_capacity() {
        let unlimited = json!({
            "usedPercent": 0,
            "windowEnd": null,
            "secondsRemaining": null,
            "unlimited": true,
        });
        let mut value = billing();
        value["limits"]["standard"]["fiveHour"] = unlimited.clone();
        value["limits"]["core"]["weekly"] = unlimited.clone();
        let result = parse(value.clone()).unwrap();
        assert!(result.usage.primary.is_none());
        assert!(result.usage.secondary.is_some());
        assert_eq!(result.usage.scoped.len(), 2);
        value["limits"]["standard"]["fiveHour"]["usedPercent"] = json!(40);
        assert!(parse(value).is_err());

        let mut all_unlimited = billing();
        for pool in ["standard", "core"] {
            for period in ["fiveHour", "weekly", "monthly"] {
                all_unlimited["limits"][pool][period] = unlimited.clone();
            }
        }
        let result = parse(all_unlimited).unwrap();
        assert!(!result.usage.has_quota());
        assert!(result.credits.is_some());
    }

    #[test]
    fn hidden_or_missing_balance_stays_unknown_and_missing_pools_are_rejected() {
        let mut value = billing();
        value["canManageOverage"] = json!(false);
        let result = parse(value).unwrap();
        assert!(result.credits.is_none());

        let mut value = billing();
        value["limits"]["core"] = Value::Null;
        assert!(parse(value).is_err());

        let mut value = billing();
        value
            .as_object_mut()
            .unwrap()
            .remove("extraUsageBalanceCents");
        assert!(parse(value).unwrap().credits.is_none());
        let mut value = billing();
        value["extraUsageBalanceCents"] = json!(0);
        assert!(parse(value).unwrap().credits.unwrap().remaining.abs() < f64::EPSILON);
        let mut value = billing();
        value["extraUsageBalanceCents"] = json!(-10);
        assert!(parse(value).is_err());
    }

    #[test]
    fn invalid_quotas_and_resets_fail_without_echoing_payloads() {
        for invalid in [json!(-1), json!(101), json!("payload-secret"), Value::Null] {
            let mut value = billing();
            value["limits"]["standard"]["fiveHour"]["usedPercent"] = invalid;
            let error = parse(value).unwrap_err();
            assert!(!error.to_string().contains("payload-secret"));
        }
        for invalid in [
            json!(0),
            json!(-1),
            json!(i64::MAX),
            json!("payload-secret"),
        ] {
            let mut value = billing();
            value["limits"]["core"]["monthly"]["secondsRemaining"] = invalid;
            assert!(parse(value).is_err());
        }
        let mut value = billing();
        value["limits"]["standard"]["weekly"]["windowEnd"] = json!("payload-secret");
        assert!(
            !parse(value)
                .unwrap_err()
                .to_string()
                .contains("payload-secret")
        );
        let mut value = billing();
        value["limits"]["standard"]
            .as_object_mut()
            .unwrap()
            .remove("monthly");
        assert!(parse(value).is_err());
    }

    #[test]
    fn reset_metadata_is_required_consistent_and_stable_across_polls() {
        let mut value = billing();
        value["limits"]["standard"]["fiveHour"]["windowEnd"] = Value::Null;
        assert!(parse(value.clone()).is_err());
        value["limits"]["standard"]["fiveHour"]["secondsRemaining"] = Value::Null;
        assert!(
            parse(value.clone()).is_err(),
            "usage cannot exist without a running window"
        );
        value["limits"]["standard"]["fiveHour"]["usedPercent"] = json!(0);
        let result = parse(value).unwrap();
        assert!(result.usage.primary.unwrap().resets_at.is_none());

        for field in ["windowEnd", "secondsRemaining"] {
            let mut value = billing();
            value["limits"]["standard"]["weekly"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(parse(value).is_err());
        }
        let mut value = billing();
        value["limits"]["standard"]["fiveHour"]["windowEnd"] =
            json!("2026-11-30T14:00:00.123456+01:00");
        value["limits"]["standard"]["fiveHour"]["secondsRemaining"] = json!(3601);
        let earlier =
            parse_billing_response(serde_json::from_value(value.clone()).unwrap(), now()).unwrap();
        let later = parse_billing_response(
            serde_json::from_value(value).unwrap(),
            now() + chrono::Duration::seconds(40),
        )
        .unwrap();
        let exact_reset = DateTime::parse_from_rfc3339("2026-11-30T13:00:00.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            earlier.usage.primary.as_ref().unwrap().resets_at,
            Some(exact_reset)
        );
        assert_eq!(
            earlier.usage.primary.unwrap().resets_at,
            later.usage.primary.unwrap().resets_at
        );
    }

    #[test]
    fn credential_validation_and_cache_scope_do_not_disclose_or_mix_accounts() {
        let selected = FetchContext::with_account("selected", " Bearer fk-selected ");
        assert_eq!(resolve_token(&selected).as_deref(), Some("fk-selected"));
        let original = credential_fingerprint(&selected).unwrap();
        let bare = FetchContext::with_account("selected", "fk-selected");
        assert_eq!(
            credential_fingerprint(&bare).as_deref(),
            Some(original.as_str())
        );
        let other = FetchContext::with_account("other", "fk-other");
        assert_ne!(credential_fingerprint(&other).unwrap(), original);
        let other_endpoint = FetchContext {
            api_base: Some("https://factory.example.test".to_string()),
            ..selected
        };
        assert_ne!(credential_fingerprint(&other_endpoint).unwrap(), original);
        assert!(authorization_header("fk-key").unwrap().is_sensitive());
        for token in [
            "",
            " ",
            "Bearer",
            "secret-marker\nkey",
            "secret-marker\0key",
        ] {
            let ctx = FetchContext::with_account("bad", token);
            let resolved = resolve_token(&ctx).unwrap();
            let error = authorization_header(&resolved).unwrap_err();
            assert!(!error.to_string().contains("secret-marker"));
            assert!(credential_fingerprint(&ctx).is_none());
        }
        for base in [
            "file:///secret-marker",
            "https://secret-marker@factory.test",
            "https://factory.test?key=secret-marker",
            "https://factory.test#secret-marker",
        ] {
            let ctx = FetchContext {
                api_base: Some(base.to_string()),
                ..FetchContext::with_account("x", "fk-x")
            };
            assert!(
                !limits_url(&ctx)
                    .unwrap_err()
                    .to_string()
                    .contains("secret-marker")
            );
        }
    }

    #[test]
    fn factory_dotenv_is_data_and_supports_documented_key_forms() {
        for content in [
            "FACTORY_API_KEY=fk-plain",
            "export FACTORY_API_KEY='fk-plain'",
            "# comment\nFACTORY_API_KEY=\"fk-plain\"",
            "FACTORY_API_KEY=fk-plain # comment",
        ] {
            assert_eq!(parse_dotenv_token(content).as_deref(), Some("fk-plain"));
        }
        assert!(parse_dotenv_token("FACTORY_API_KEY=\nOTHER=fk-other").is_none());
        assert!(parse_dotenv_token("FACTORY_API_KEY='unfinished").is_none());
        assert_eq!(
            parse_dotenv_token("FACTORY_API_KEY=$(command)").as_deref(),
            Some("$(command)")
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(read_dotenv_token(dir.path()).is_none());
        let env = dir.path().join(".env");
        std::fs::write(&env, "FACTORY_API_KEY=fk-file").unwrap();
        assert_eq!(read_dotenv_token(&env).as_deref(), Some("fk-file"));
        std::fs::write(&env, "x".repeat(65 * 1024)).unwrap();
        assert!(read_dotenv_token(&env).is_none());
    }

    #[tokio::test]
    async fn real_dispatcher_fetches_selected_account_and_preserves_all_output_data() {
        use crate::render::{human, robot};
        use crate::test_utils::make_test_provider_payload_minimal;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/regional/api/billing/limits"))
            .and(header("authorization", "Bearer fk-selected-secret"))
            .and(header("accept", "application/json"))
            .and(header(
                "user-agent",
                format!("caut/{}", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(billing()))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = FetchContext {
            api_base: Some(format!("{}/regional/", server.uri())),
            ..context(&server)
        };
        let plan = fetch_plan();
        assert_eq!(plan.provider, Provider::Factory);
        assert_eq!(plan.strategies[0].kind, FetchKind::ApiToken);
        assert!((plan.strategies[0].is_available)(&ctx));
        let fetched = crate::providers::execute(Provider::Factory, "factory-api", &ctx)
            .await
            .unwrap();
        let mut payload = make_test_provider_payload_minimal("factory", "api");
        payload.usage = fetched.usage;
        payload.credits = fetched.credits;
        let json: Value = serde_json::from_str(
            &robot::render_usage_json(std::slice::from_ref(&payload), false).unwrap(),
        )
        .unwrap();
        assert_eq!(
            json["data"][0]["usage"]["scoped"].as_array().unwrap().len(),
            3
        );
        assert_eq!(
            json["data"][0]["usage"]["tertiary"]["windowMinutes"],
            43_200
        );
        assert!((json["data"][0]["credits"]["remaining"].as_f64().unwrap() - 12.34).abs() < 1e-9);
        let rendered = human::render_usage(&[payload], true).unwrap();
        assert!(rendered.contains("Standard (5-hour)"));
        assert!(rendered.contains("Standard (30-day)"));
        assert!(rendered.contains("Droid Core"));
        assert!(rendered.contains("Credits: 12.3 left"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("cookie").is_none());
    }

    #[tokio::test]
    async fn http_errors_are_classified_and_never_echo_secret_bodies() {
        for status in [401, 403, 429, 500] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(LIMITS_PATH))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "17")
                        .set_body_string("fk-selected-secret payload-secret"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch("factory-api", &context(&server)).await.unwrap_err();
            assert!(!error.to_string().contains("secret"));
            match status {
                401 | 403 => assert!(matches!(error, CautError::AuthInvalid { .. })),
                429 => assert!(
                    matches!(error, CautError::RateLimited { retry_after: Some(delay), .. } if delay == Duration::from_secs(17))
                ),
                _ => assert!(matches!(
                    error,
                    CautError::ProviderApiError {
                        status_code: Some(500),
                        ..
                    }
                )),
            }
        }
    }

    #[tokio::test]
    async fn redirects_never_forward_credentials() {
        let destination = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(billing()))
            .expect(0)
            .mount(&destination)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}{LIMITS_PATH}", destination.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            fetch("factory-api", &context(&server)).await.unwrap_err(),
            CautError::ProviderApiError {
                status_code: Some(302),
                ..
            }
        ));
        assert!(destination.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn response_size_and_json_validation_bound_untrusted_responses() {
        for body in [
            "payload-secret".to_string(),
            "x".repeat(MAX_RESPONSE_BYTES + 1),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch("factory-api", &context(&server)).await.unwrap_err();
            assert!(matches!(error, CautError::ParseResponse(_)));
            assert!(!error.to_string().contains("payload-secret"));
        }
    }

    #[tokio::test]
    async fn deadline_bounds_requests_and_already_elapsed_deadlines_do_not_send() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(1))
                    .set_body_json(billing()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut ctx = context(&server);
        ctx.deadline = Some(tokio::time::Instant::now() + Duration::from_millis(200));
        assert!(matches!(
            fetch("factory-api", &ctx).await.unwrap_err(),
            CautError::TimeoutWithProvider { .. }
        ));
        ctx.deadline = Some(tokio::time::Instant::now());
        assert!(matches!(
            fetch("factory-api", &ctx).await.unwrap_err(),
            CautError::TimeoutWithProvider { .. }
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
