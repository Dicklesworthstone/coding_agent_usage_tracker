//! `OpenCode` Go subscription usage from its documented read-only API.
//! See <https://opencode.ai/docs/console/go/#usage>.

use chrono::{DateTime, Utc};
use reqwest::{StatusCode, Url, header};
use serde::Deserialize;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const PROVIDER: Provider = Provider::OpenCode;
const API_BASE: &str = "https://opencode.ai/inference/go/v1";

/// Create the fetch plan for `OpenCode` Go.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        PROVIDER,
        vec![FetchStrategy {
            id: "opencode-go-api",
            kind: FetchKind::ApiToken,
            is_available: |ctx| resolve_key(ctx).is_some(),
            should_fallback: |_| false,
        }],
    )
}

pub(crate) fn resolve_key(ctx: &FetchContext) -> Option<String> {
    // An explicitly selected empty credential must never select an ambient login.
    ctx.account_token
        .clone()
        .or_else(|| common::resolve_secret(ctx, PROVIDER, &["OPENCODE_GO_API_KEY"]))
}

/// Resolve the same validated local inputs for diagnostics and live usage.
pub(crate) fn request_inputs(ctx: &FetchContext) -> Result<(Url, String)> {
    let url = usage_url(ctx)?;
    let raw = resolve_key(ctx).ok_or_else(|| {
        common::missing_credential(
            PROVIDER,
            "set OPENCODE_GO_API_KEY or select a Go token account",
        )
    })?;
    let key = common::strip_bearer(&raw);
    // Older OpenCode token accounts can contain cookie headers. Accept only
    // the RFC 6750 bearer token grammar before choosing this API strategy.
    let unpadded = key.trim_end_matches('=');
    if unpadded.is_empty()
        || !unpadded
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~+/".contains(&c))
    {
        return Err(CautError::AuthInvalid {
            provider: PROVIDER.cli_name().into(),
            reason: "expected an OpenCode Go API key".into(),
        });
    }
    Ok((url, key.to_owned()))
}

fn usage_url(ctx: &FetchContext) -> Result<Url> {
    let invalid = || {
        CautError::Config(
            "opencode api_base must be an HTTP(S) base URL without credentials, query, or fragment"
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
    url.set_path(&format!("{}/usage", url.path().trim_end_matches('/')));
    Ok(url)
}

#[derive(Deserialize)]
struct Report {
    usage: Meters,
}

#[derive(Deserialize)]
struct Meters {
    rolling: Meter,
    weekly: Meter,
    monthly: Meter,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meter {
    percent: u8,
    resets_at: DateTime<Utc>,
}

impl Meter {
    fn window(self, minutes: Option<i32>) -> Result<RateWindow> {
        if self.percent > 100 {
            return Err(CautError::ParseResponse(
                "OpenCode Go usage percent exceeds 100".into(),
            ));
        }
        Ok(RateWindow {
            used_percent: f64::from(self.percent),
            window_minutes: minutes,
            resets_at: Some(self.resets_at),
            reset_description: None,
        })
    }
}

/// Run one strategy from [`fetch_plan`].
///
/// # Errors
/// Returns a credential, transport, entitlement, or parse error when a Go
/// subscription cannot supply its meters.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "opencode-go-api" {
        return Err(super::unknown_strategy(PROVIDER, strategy_id));
    }
    let (url, key) = request_inputs(ctx)?;
    let response = common::http_client()?
        .get(url)
        .bearer_auth(key)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| common::map_send_error(PROVIDER, &e))?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .map(std::time::Duration::from_secs);
        return Err(CautError::RateLimited {
            provider: PROVIDER.cli_name().into(),
            retry_after,
            message: "OpenCode Go usage endpoint throttled".into(),
        });
    }
    if status == StatusCode::FORBIDDEN {
        return Err(CautError::ProviderApiError {
            provider: PROVIDER.cli_name().into(),
            status_code: Some(403),
            message: "this key is not entitled to OpenCode Go usage".into(),
        });
    }
    if !status.is_success() {
        return Err(common::status_error(PROVIDER, status, ""));
    }
    let report: Report = response
        .json()
        .await
        .map_err(|_| CautError::ParseResponse("invalid OpenCode Go quota response".into()))?;
    let mut usage = UsageSnapshot::empty();
    usage.primary = Some(report.usage.rolling.window(Some(300))?);
    usage.secondary = Some(report.usage.weekly.window(Some(7 * 24 * 60))?);
    // Monthly follows the subscription's actual billing period.
    usage.tertiary = Some(report.usage.monthly.window(None)?);
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn selected_keys_preserve_entitlement_throttle_and_malformed_meter_errors() {
        for (status, retry) in [(403, None), (429, Some(120)), (200, None)] {
            let server = MockServer::start().await;
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("work", "selected-key")
            };
            let mut response = ResponseTemplate::new(status).set_body_json(serde_json::json!({
                "usage": {
                    "rolling": {"percent": 101, "resetsAt": "2026-11-21T15:00:00Z"},
                    "weekly": {"percent": 50, "resetsAt": "2026-11-23T00:00:00Z"},
                    "monthly": {"percent": 20, "resetsAt": "2026-12-01T00:00:00Z"}
                }
            }));
            if retry.is_some() {
                response = response.insert_header("Retry-After", "120");
            }
            Mock::given(method("GET"))
                .and(wiremock::matchers::header(
                    "Authorization",
                    "Bearer selected-key",
                ))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch("opencode-go-api", &ctx).await.unwrap_err();
            match status {
                403 => assert!(matches!(
                    error,
                    CautError::ProviderApiError {
                        status_code: Some(403),
                        ..
                    }
                )),
                429 => assert_eq!(
                    error.retry_after(),
                    retry.map(std::time::Duration::from_secs)
                ),
                _ => assert!(matches!(error, CautError::ParseResponse(_))),
            }
        }
    }

    #[tokio::test]
    async fn cookie_or_empty_selection_never_queries_another_account() {
        let server = MockServer::start().await;
        for token in ["session=private", "", "Bearer ", "header\nvalue"] {
            let ctx = FetchContext {
                api_base: Some(server.uri()),
                ..FetchContext::with_account("work", token)
            };
            assert!(matches!(
                fetch("opencode-go-api", &ctx).await,
                Err(CautError::AuthInvalid { .. })
            ));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
