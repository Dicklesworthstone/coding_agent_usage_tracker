//! Read the prepaid Kimi K2 wallet from Kimrel's usage endpoint.
//!
//! <https://kimrel.com/api-docs> documents the credit endpoint and
//! `X-Credits-Remaining`. This wallet is independent of Kimi Code quotas.

use reqwest::{StatusCode, Url, header};
use serde_json::Value;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy, ProviderFetch};
use crate::core::models::{CreditsSnapshot, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const PROVIDER: Provider = Provider::KimiK2;
const API_BASE: &str = "https://kimrel.com/api";
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Create the fetch plan for the Kimrel wallet.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        PROVIDER,
        vec![FetchStrategy {
            id: "kimik2-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_key(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

pub(crate) fn resolve_key(ctx: &FetchContext) -> Option<String> {
    // KIMI_API_KEY can be a Moonshot credential. Only service-specific
    // environment variables are eligible for transmission to Kimrel.
    ctx.account_token
        .clone()
        .or_else(|| common::resolve_secret(ctx, PROVIDER, &["KIMREL_API_KEY", "KIMI_K2_API_KEY"]))
}

/// Resolve the same validated local inputs for diagnostics and live usage.
pub(crate) fn request_inputs(ctx: &FetchContext) -> Result<(Url, String)> {
    let url = credits_url(ctx)?;
    let raw = resolve_key(ctx).ok_or_else(|| {
        common::missing_credential(
            PROVIDER,
            "set KIMREL_API_KEY or select a Kimrel token account",
        )
    })?;
    let key = common::strip_bearer(&raw);
    if key.is_empty() || key.bytes().any(|byte| !byte.is_ascii_graphic()) {
        return Err(CautError::AuthInvalid {
            provider: PROVIDER.cli_name().into(),
            reason: "expected a non-empty Kimrel API key without whitespace".into(),
        });
    }
    Ok((url, key.to_owned()))
}

fn credits_url(ctx: &FetchContext) -> Result<Url> {
    let invalid = || {
        CautError::Config(
            "kimik2 api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .into(),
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
        "{}/user/credits",
        url.path().trim_end_matches('/')
    ));
    Ok(url)
}

fn invalid_balance() -> CautError {
    CautError::ParseResponse("Kimrel returned no valid remaining credit balance".into())
}

fn balance(value: &str) -> Result<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|amount| amount.is_finite() && *amount >= 0.0)
        .ok_or_else(invalid_balance)
}

async fn remaining_credits(mut response: reqwest::Response) -> Result<f64> {
    if let Some(value) = response.headers().get("X-Credits-Remaining") {
        return balance(value.to_str().map_err(|_| invalid_balance())?);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| common::map_send_error(PROVIDER, &error))?
    {
        if chunk.len() > MAX_BODY_BYTES - body.len() {
            return Err(CautError::ParseResponse(
                "Kimrel credit report is too large".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let report: Value = serde_json::from_slice(&body).map_err(|_| invalid_balance())?;
    if report.get("error").is_some_and(|error| !error.is_null())
        || report.get("success") == Some(&Value::Bool(false))
    {
        return Err(invalid_balance());
    }
    // The published docs give the semantics, but no fixed JSON schema.
    // Accept only fields explicitly naming remaining credits. A generic
    // "total", purchase amount or usage count need not be the wallet balance.
    let wallet = report.get("data").unwrap_or(&report);
    let value = [
        "creditsRemaining",
        "credits_remaining",
        "remainingCredits",
        "remaining_credits",
    ]
    .iter()
    .find_map(|name| wallet.get(*name))
    .or_else(|| wallet.pointer("/credits/remaining"))
    .ok_or_else(invalid_balance)?;
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|amount| amount.is_finite() && *amount >= 0.0)
            .ok_or_else(invalid_balance),
        Value::String(text) => balance(text),
        _ => Err(invalid_balance()),
    }
}

/// Fetch the remaining credit balance without generating a billable completion.
///
/// # Errors
/// Returns an error for invalid credentials, throttling, and unreadable balances.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<ProviderFetch> {
    if strategy_id != "kimik2-api" {
        return Err(super::unknown_strategy(PROVIDER, strategy_id));
    }
    let (url, key) = request_inputs(ctx)?;
    let response = common::http_client()?
        .get(url)
        .bearer_auth(key)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| common::map_send_error(PROVIDER, &error))?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|seconds| seconds.parse().ok())
            .map(std::time::Duration::from_secs);
        return Err(CautError::RateLimited {
            provider: PROVIDER.cli_name().into(),
            retry_after,
            message: "Kimrel credit endpoint throttled".into(),
        });
    }
    if !response.status().is_success() {
        return Err(common::status_error(PROVIDER, response.status(), ""));
    }
    let remaining = remaining_credits(response).await?;
    let usage = UsageSnapshot::empty();
    let credits = CreditsSnapshot {
        remaining,
        updated_at: usage.updated_at,
        events: Vec::new(),
    };
    Ok(ProviderFetch {
        credits: Some(credits),
        usage,
        captured_scope: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn wallet_data_requires_an_explicit_nonnegative_remaining_amount() {
        let server = MockServer::start().await;
        let ctx = FetchContext {
            api_base: Some(format!("{}/api", server.uri())),
            ..FetchContext::with_account("personal", "kimrel-test-key")
        };
        for (body, expected) in [
            (
                serde_json::json!({"data": {"creditsRemaining": "0"}}),
                Some(0.0),
            ),
            (
                serde_json::json!({"credits": {"remaining": 1.5}}),
                Some(1.5),
            ),
            (serde_json::json!({"total": 200, "used": 10}), None),
            (serde_json::json!({"creditsRemaining": -2}), None),
            (serde_json::json!({"creditsRemaining": "NaN"}), None),
            (
                serde_json::json!({"error": "unauthorized", "creditsRemaining": 0}),
                None,
            ),
        ] {
            let mock = Mock::given(method("GET"))
                .and(path("/api/user/credits"))
                .and(header("Authorization", "Bearer kimrel-test-key"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let result = fetch("kimik2-api", &ctx).await;
            if let Some(expected) = expected {
                let result = result.unwrap();
                assert_eq!(
                    result.credits.map(|credits| credits.remaining),
                    Some(expected)
                );
                assert!(!result.usage.has_quota());
            } else {
                assert!(matches!(result, Err(CautError::ParseResponse(_))));
            }
            drop(mock);
        }
    }

    #[tokio::test]
    async fn unsuccessful_status_takes_precedence_over_balance_headers() {
        let server = MockServer::start().await;
        let ctx = FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("work", "test-token")
        };
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "180")
                    .insert_header("X-Credits-Remaining", "200"),
            )
            .mount(&server)
            .await;
        let error = fetch("kimik2-api", &ctx).await.unwrap_err();
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(180))
        );
    }
}
