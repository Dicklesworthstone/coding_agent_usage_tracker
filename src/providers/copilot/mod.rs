//! GitHub Copilot subscription quotas.
//!
//! Reads the same `copilot_internal/user` response that VS Code uses for its
//! account menu. This is an internal GitHub endpoint, not the organization
//! billing/metrics API. The wire contract is defined in Microsoft's
//! `vscode` repository, `extensions/copilot/src/platform/chat/common/`
//! (`chatQuotaService.ts`, `chatQuotaServiceImpl.ts`) and
//! `src/vs/workbench/services/chat/common/chatEntitlementService.ts`.
//!
//! Credentials come from an explicitly selected caut token account, then
//! Copilot CLI's documented environment variables, caut's keyring, or the
//! GitHub CLI's github.com login. No credentials are written or refreshed.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::core::cli_runner::run_command;
use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const STRATEGY_API: &str = "copilot-api";
const API_BASE: &str = "https://api.github.com";
const API_VERSION: &str = "2025-04-01";
const TOKEN_ENV_VARS: &[&str] = &["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];
const GH_AUTH_TIMEOUT: Duration = Duration::from_secs(5);

/// Create the fetch plan for Copilot.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Copilot,
        vec![FetchStrategy {
            id: STRATEGY_API,
            kind: FetchKind::ApiToken,
            is_available: |ctx| direct_token(ctx).is_some() || which::which("gh").is_ok(),
            // A rejected credential must never fall through to another login.
            should_fallback: |_| false,
        }],
    )
}

/// Run one strategy from the Copilot fetch plan.
///
/// # Errors
/// Returns authentication, transport, API, or malformed-quota errors.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != STRATEGY_API {
        return Err(super::unknown_strategy(Provider::Copilot, strategy_id));
    }
    let endpoint = usage_endpoint(ctx)?;
    let token = if let Some(token) = direct_token(ctx) {
        token
    } else {
        validate_github_cli_host(&endpoint)?;
        let program = which::which("gh").map_err(|_| missing_credential())?;
        github_cli_token(&program).await?
    };
    let client = common::http_client()?;
    fetch_usage(&client, normalize_token(&token)?, endpoint).await
}

/// Resolve only credentials whose contents can be checked synchronously.
/// Preserve an explicitly supplied empty token so it fails instead of
/// silently selecting the user's ambient GitHub account.
fn direct_token(ctx: &FetchContext) -> Option<String> {
    ctx.account_token.clone().or_else(|| {
        common::resolve_secret(&FetchContext::default(), Provider::Copilot, TOKEN_ENV_VARS)
    })
}

/// Scope saved observations to the same direct credential as live requests.
/// The GitHub CLI's mutable active login cannot be verified passively, so it
/// deliberately remains uncacheable until a direct token is supplied.
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let token = direct_token(ctx)?;
    let token = normalize_token(&token).ok()?;
    authorization_header(token).ok()?;
    let endpoint = usage_endpoint(ctx).ok()?;
    let material = serde_json::json!([token, endpoint.as_str()]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

/// Inspect passive acquisition options without invoking gh or sending credentials.
/// A false result means the CLI is available but its login remains unverified.
pub(crate) fn local_credential_source(ctx: &FetchContext) -> Result<bool> {
    let endpoint = usage_endpoint(ctx)?;
    if let Some(token) = direct_token(ctx) {
        normalize_token(&token)?;
        return Ok(true);
    }
    validate_github_cli_host(&endpoint)?;
    which::which("gh").map_err(|_| missing_credential())?;
    Ok(false)
}

fn normalize_token(token: &str) -> Result<&str> {
    let token = common::strip_bearer(token);
    let token = token.strip_prefix("token ").unwrap_or(token).trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(CautError::AuthInvalid {
            provider: Provider::Copilot.cli_name().to_owned(),
            reason: "expected a non-empty GitHub token without whitespace".to_owned(),
        });
    }
    Ok(token)
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let mut authorization =
        HeaderValue::from_str(&format!("token {token}")).map_err(|_| CautError::AuthInvalid {
            provider: Provider::Copilot.cli_name().to_owned(),
            reason: "GitHub token contains invalid header characters".to_owned(),
        })?;
    authorization.set_sensitive(true);
    Ok(authorization)
}

fn missing_credential() -> CautError {
    common::missing_credential(
        Provider::Copilot,
        "set COPILOT_GITHUB_TOKEN, GH_TOKEN, or GITHUB_TOKEN, add a Copilot token account, or run 'gh auth login --hostname github.com'",
    )
}

fn validate_github_cli_host(endpoint: &Url) -> Result<()> {
    if endpoint.scheme() != "https"
        || endpoint.host_str() != Some("api.github.com")
        || endpoint.port_or_known_default() != Some(443)
    {
        return Err(common::missing_credential(
            Provider::Copilot,
            "a custom Copilot API host requires a token account or COPILOT_GITHUB_TOKEN for that host",
        ));
    }
    Ok(())
}

async fn github_cli_token(program: &Path) -> Result<String> {
    let program = program.to_str().ok_or_else(missing_credential)?;
    // Explicitly request github.com; GH_HOST may point at an unrelated
    // enterprise login whose token must not be sent to api.github.com.
    let output = run_command(
        program,
        &["auth", "token", "--hostname", "github.com"],
        GH_AUTH_TIMEOUT,
    )
    .await?;
    if !output.success() {
        // gh output can contain credentials. Do not include stdout/stderr.
        return Err(missing_credential());
    }
    normalize_token(&output.stdout).map(str::to_owned)
}

fn usage_endpoint(ctx: &FetchContext) -> Result<Url> {
    let base = ctx.api_base.as_deref().unwrap_or(API_BASE).trim();
    let invalid_base = || {
        CautError::Config(
            "Copilot api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .to_owned(),
        )
    };
    let mut url = Url::parse(base).map_err(|_| invalid_base())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_base());
    }
    url.set_path(&format!(
        "{}/copilot_internal/user",
        url.path().trim_end_matches('/')
    ));
    Ok(url)
}

async fn fetch_usage(client: &Client, token: &str, endpoint: Url) -> Result<UsageSnapshot> {
    let response = client
        .get(endpoint)
        .header(AUTHORIZATION, authorization_header(token)?)
        .header("Accept", "application/json")
        .header("X-GitHub-Api-Version", API_VERSION)
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::Copilot, &error))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .map(Duration::from_secs);
    let exhausted_api_limit = response
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0");
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && (retry_after.is_some() || exhausted_api_limit))
    {
        return Err(CautError::RateLimited {
            provider: Provider::Copilot.cli_name().to_owned(),
            retry_after,
            message: "GitHub temporarily limited Copilot quota requests".to_owned(),
        });
    }
    if !status.is_success() {
        // Error bodies can echo tokens. Keep only the HTTP status and an
        // actionable message; never copy remote response text into logs.
        let reason = if matches!(status.as_u16(), 401 | 403) {
            "GitHub rejected the credential; check its Copilot access or sign in again"
        } else if status == StatusCode::NOT_FOUND {
            "Copilot quota is unavailable for this account or API host"
        } else {
            "Copilot quota request failed"
        };
        return Err(common::status_error(Provider::Copilot, status, reason));
    }
    let body = response
        .text()
        .await
        .map_err(|error| common::map_send_error(Provider::Copilot, &error))?;
    let data = serde_json::from_str(&body).map_err(|_| {
        CautError::ParseResponse("Copilot returned an invalid quota response".to_owned())
    })?;
    normalize_usage(data)
}

// GitHub's credit-based response can encode entitlement/counts as strings;
// the earlier premium-request response uses JSON numbers.
#[derive(Deserialize)]
#[serde(untagged)]
enum QuotaNumber {
    Number(f64),
    Text(String),
}

impl QuotaNumber {
    fn value(&self) -> Result<f64> {
        let number = match self {
            Self::Number(value) => Some(*value),
            Self::Text(value) => value.trim().parse().ok(),
        };
        number.filter(|value| value.is_finite()).ok_or_else(|| {
            CautError::ParseResponse("Copilot quota contains an invalid numeric value".to_owned())
        })
    }
}

#[derive(Default, Deserialize)]
struct QuotaSnapshot {
    entitlement: Option<QuotaNumber>,
    percent_remaining: Option<QuotaNumber>,
    quota_remaining: Option<QuotaNumber>,
    remaining: Option<QuotaNumber>,
    #[serde(default)]
    unlimited: bool,
    has_quota: Option<bool>,
    // Business seats use numeric 0 for an unspecified reset; other responses
    // contain timestamp strings or epochs. Unusable values fall back below.
    quota_reset_at: Option<serde_json::Value>,
    reset_date: Option<String>,
}

impl QuotaSnapshot {
    // -1 is the protocol's exact unlimited sentinel, not a measured value.
    #[allow(clippy::float_cmp)]
    fn window(&self, reset: Option<DateTime<Utc>>) -> Result<Option<RateWindow>> {
        let entitlement = self
            .entitlement
            .as_ref()
            .map(QuotaNumber::value)
            .transpose()?;
        let percent = self
            .percent_remaining
            .as_ref()
            .map(QuotaNumber::value)
            .transpose()?;
        let remaining = self
            .quota_remaining
            .as_ref()
            .or(self.remaining.as_ref())
            .map(QuotaNumber::value)
            .transpose()?;
        if entitlement.is_some_and(|value| value < 0.0 && value != -1.0) {
            return Err(CautError::ParseResponse(
                "Copilot returned a negative quota entitlement".to_owned(),
            ));
        }
        let unlimited = self.unlimited || entitlement == Some(-1.0);
        let used_percent = if unlimited {
            // Unlimited per-user enterprise pools can still be exhausted.
            // Otherwise there is no finite allowance to show as a percent.
            if self.has_quota != Some(false) {
                return Ok(None);
            }
            100.0
        } else if entitlement == Some(0.0) {
            // Free/managed accounts can include unallocated placeholders.
            // Zero entitlement does not establish a full or empty allowance.
            return Ok(None);
        } else if let Some(percent) = percent {
            // has_quota=false is emitted on finite credit-based snapshots
            // even when credits remain. Their percentage is authoritative.
            100.0 - percent.clamp(0.0, 100.0)
        } else if let (Some(limit), Some(left)) = (entitlement, remaining) {
            ((limit - left) / limit * 100.0).clamp(0.0, 100.0)
        } else {
            return Err(CautError::ParseResponse(
                "Copilot quota lacks a remaining percentage or entitlement/count pair".to_owned(),
            ));
        };
        let resets_at = self
            .quota_reset_at
            .as_ref()
            .and_then(common::parse_timestamp)
            .or_else(|| {
                self.reset_date
                    .as_deref()
                    .and_then(common::parse_timestamp_str)
            })
            .or(reset);
        Ok(Some(RateWindow {
            used_percent,
            // Calendar months have no constant length; use the API deadline.
            window_minutes: None,
            resets_at,
            reset_description: None,
        }))
    }
}

#[derive(Default, Deserialize)]
struct LegacyQuotas {
    chat: Option<QuotaNumber>,
    completions: Option<QuotaNumber>,
}

#[derive(Deserialize)]
struct CopilotUsageResponse {
    copilot_plan: Option<String>,
    login: Option<String>,
    email: Option<String>,
    #[serde(default)]
    organization_login_list: Vec<String>,
    quota_reset_date_utc: Option<String>,
    quota_reset_date: Option<String>,
    limited_user_reset_date: Option<String>,
    quota_snapshots: Option<BTreeMap<String, QuotaSnapshot>>,
    monthly_quotas: Option<LegacyQuotas>,
    limited_user_quotas: Option<LegacyQuotas>,
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn normalize_usage(data: CopilotUsageResponse) -> Result<UsageSnapshot> {
    let reset = [
        data.quota_reset_date_utc.as_deref(),
        data.quota_reset_date.as_deref(),
        data.limited_user_reset_date.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(common::parse_timestamp_str);
    let mut quotas = data.quota_snapshots.unwrap_or_default();
    // A modern entry, including unlimited/zero entitlement, supersedes a
    // legacy count. Do not resurrect stale legacy quotas for that category.
    if let (Some(monthly), Some(remaining)) = (data.monthly_quotas, data.limited_user_quotas) {
        for (name, limit, left) in [
            ("chat", monthly.chat, remaining.chat),
            ("completions", monthly.completions, remaining.completions),
        ] {
            if let (Some(limit), Some(left)) = (limit, left) {
                quotas
                    .entry(name.to_owned())
                    .or_insert_with(|| QuotaSnapshot {
                        entitlement: Some(limit),
                        remaining: Some(left),
                        ..QuotaSnapshot::default()
                    });
            }
        }
    }
    let mut snapshot = UsageSnapshot {
        identity: Some(ProviderIdentity {
            account_email: nonempty(data.email).or_else(|| nonempty(data.login)),
            account_organization: nonempty(Some(data.organization_login_list.join(", "))),
            login_method: Some(nonempty(data.copilot_plan).unwrap_or_else(|| "api".to_owned())),
        }),
        ..UsageSnapshot::empty()
    };
    let premium = if quotas.contains_key("premium_models") {
        ("premium_models", "Premium AI credits")
    } else {
        ("premium_interactions", "Premium requests")
    };
    let mut recognized = false;
    for (name, label) in [premium, ("chat", "Chat"), ("completions", "Completions")] {
        let Some(quota) = quotas.get(name) else {
            continue;
        };
        recognized = true;
        if let Some(window) = quota.window(reset)? {
            if name == premium.0 {
                snapshot.primary = Some(window.clone());
            } else if name == "chat" {
                snapshot.secondary = Some(window.clone());
            }
            snapshot.scoped.push(ScopedWindow {
                label: label.to_owned(),
                kind: Some(name.to_owned()),
                severity: None,
                is_active: false,
                window,
            });
        }
    }
    if !recognized {
        return Err(CautError::ParseResponse(
            "Copilot returned no supported quota information".to_owned(),
        ));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use serde_json::{Value, json};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn normalize(value: Value) -> Result<UsageSnapshot> {
        normalize_usage(serde_json::from_value(value).unwrap())
    }

    fn assert_used(window: &RateWindow, expected: f64) {
        assert!(
            (window.used_percent - expected).abs() < 1e-9,
            "expected {expected}% used, got {}",
            window.used_percent
        );
    }

    fn context(server: &MockServer) -> FetchContext {
        FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("selected", "Bearer selected-token")
        }
    }

    fn paid_response() -> Value {
        json!({
            "copilot_plan": "individual_pro",
            "login": "fixture-user",
            "organization_login_list": ["fixture-org"],
            "quota_reset_date": "2026-12-01",
            "quota_reset_date_utc": "2026-12-01T05:00:00Z",
            "quota_snapshots": {
                "premium_interactions": {
                    "entitlement": 300,
                    "percent_remaining": 75.0,
                    "remaining": 225,
                    "unlimited": false
                },
                "chat": {"entitlement": 0, "unlimited": true},
                "completions": {"entitlement": -1, "unlimited": true}
            }
        })
    }

    // Sanitized Business-seat response from issue #14. The API's percentage
    // is authoritative even when the credit counts imply a different value.
    fn business_response() -> Value {
        json!({
            "access_type_sku": "copilot_for_business_seat_quota",
            "copilot_plan": "business",
            "token_based_billing": true,
            "quota_reset_date": "2027-01-01",
            "quota_reset_date_utc": "2027-01-01T00:00:00.000Z",
            "quota_snapshots": {
                "chat": {
                    "overage_count": 0, "overage_permitted": false,
                    "percent_remaining": 100.0, "quota_id": "chat",
                    "quota_remaining": 0.0, "unlimited": true,
                    "timestamp_utc": "2026-12-06T14:44:37.569Z", "has_quota": true,
                    "quota_reset_at": 0, "token_based_billing": true,
                    "credits_used": 0, "overage_entitlement": 0,
                    "remaining": 0, "entitlement": 0
                },
                "completions": {
                    "overage_count": 0, "overage_permitted": false,
                    "percent_remaining": 100.0, "quota_id": "completions",
                    "quota_remaining": 0.0, "unlimited": true,
                    "timestamp_utc": "2026-12-06T14:44:37.569Z", "has_quota": true,
                    "quota_reset_at": 0, "token_based_billing": true,
                    "credits_used": 0, "overage_entitlement": 0,
                    "remaining": 0, "entitlement": 0
                },
                "premium_interactions": {
                    "overage_count": 0, "overage_permitted": true,
                    "percent_remaining": 92.5, "quota_id": "premium_interactions",
                    "quota_remaining": 11107.0, "unlimited": false,
                    "timestamp_utc": "2026-12-06T14:44:37.569Z", "has_quota": true,
                    "quota_reset_at": 0, "token_based_billing": true,
                    "credits_used": 909, "overage_entitlement": 0,
                    "remaining": 11107, "entitlement": 12000
                }
            }
        })
    }

    #[test]
    fn plan_supports_api_and_auto_without_switching_accounts_on_error() {
        let plan = fetch_plan();
        assert_eq!(plan.provider, Provider::Copilot);
        assert_eq!(plan.strategies.len(), 1);
        assert_eq!(plan.for_mode(SourceMode::Api).len(), 1);
        assert_eq!(plan.for_mode(SourceMode::Auto).len(), 1);
        assert!(plan.for_mode(SourceMode::OAuth).is_empty());
        assert!(plan.for_mode(SourceMode::Cli).is_empty());
        let ctx = FetchContext::with_account("work", "selected");
        assert!((plan.strategies[0].is_available)(&ctx));
        assert!(!(plan.strategies[0].should_fallback)(
            &CautError::AuthExpired {
                provider: "copilot".to_owned()
            }
        ));
    }

    #[test]
    fn paid_quota_preserves_reset_plan_and_account_identity() {
        let snapshot = normalize(paid_response()).unwrap();
        let primary = snapshot.primary.as_ref().unwrap();
        assert_used(primary, 25.0);
        assert_eq!(primary.window_minutes, None);
        assert_eq!(
            primary.resets_at,
            common::parse_timestamp_str("2026-12-01T05:00:00Z")
        );
        assert!(snapshot.secondary.is_none());
        assert!(snapshot.tertiary.is_none());
        assert_eq!(snapshot.scoped.len(), 1);
        assert_eq!(snapshot.scoped[0].label, "Premium requests");
        let identity = snapshot.identity.unwrap();
        assert_eq!(identity.account_email.as_deref(), Some("fixture-user"));
        assert_eq!(
            identity.account_organization.as_deref(),
            Some("fixture-org")
        );
        assert_eq!(identity.plan(), Some("individual_pro"));
    }

    #[test]
    fn credit_quota_prefers_new_category_and_keeps_finite_percentage() {
        let snapshot = normalize(json!({
            "copilot_plan": "business",
            "token_based_billing": true,
            "quota_snapshots": {
                "premium_models": {
                    "entitlement": "1000",
                    "percent_remaining": 60,
                    "has_quota": false,
                    "quota_reset_at": "2026-12-02T03:04:05Z"
                },
                "premium_interactions": {"entitlement": 300, "percent_remaining": 0},
                "chat": {"entitlement": 50, "percent_remaining": 80},
                "completions": {"entitlement": "2000", "remaining": "500"}
            }
        }))
        .unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 40.0);
        assert_used(snapshot.secondary.as_ref().unwrap(), 20.0);
        assert_eq!(snapshot.scoped.len(), 3);
        assert_eq!(snapshot.scoped[0].kind.as_deref(), Some("premium_models"));
        assert_used(&snapshot.scoped[2].window, 75.0);
        assert_eq!(
            snapshot.primary.unwrap().resets_at,
            common::parse_timestamp_str("2026-12-02T03:04:05Z")
        );
    }

    #[test]
    fn unlimited_and_unallocated_quotas_do_not_invent_percentages() {
        let snapshot = normalize(json!({
            "copilot_plan": "enterprise",
            "quota_snapshots": {
                "premium_models": {"unlimited": true, "entitlement": -1},
                "premium_interactions": {"percent_remaining": 0, "entitlement": 300},
                "chat": {"unlimited": false, "entitlement": 0, "percent_remaining": 0},
                "completions": {"entitlement": "-1", "has_quota": true}
            }
        }))
        .unwrap();
        assert!(!snapshot.has_quota());
        assert_eq!(snapshot.scoped, Vec::<ScopedWindow>::new());
        assert_eq!(snapshot.identity.unwrap().plan(), Some("enterprise"));
    }

    #[test]
    fn exhausted_shared_pool_remains_visible() {
        let snapshot = normalize(json!({
            "quota_snapshots": {
                "premium_interactions": {
                    "unlimited": true, "entitlement": -1, "has_quota": false,
                    "percent_remaining": 100
                }
            }
        }))
        .unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 100.0);
    }

    #[test]
    fn precise_fractional_remaining_takes_precedence_over_truncated_count() {
        let snapshot = normalize(json!({
            "quota_snapshots": {
                "premium_interactions": {
                    "entitlement": 300, "quota_remaining": 93.5, "remaining": 93
                }
            }
        }))
        .unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 206.5 / 3.0);
    }

    #[test]
    fn legacy_free_quotas_include_zero_remaining_and_reset_date() {
        let snapshot = normalize(json!({
            "copilot_plan": "free",
            "monthly_quotas": {"chat": 50, "completions": 2000},
            "limited_user_quotas": {"chat": 40, "completions": 0},
            "limited_user_reset_date": "2026-12-01"
        }))
        .unwrap();
        assert!(snapshot.primary.is_none());
        assert_used(snapshot.secondary.as_ref().unwrap(), 20.0);
        assert_used(&snapshot.scoped[1].window, 100.0);
        assert_eq!(
            snapshot.secondary.unwrap().resets_at,
            common::parse_timestamp_str("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn modern_unlimited_chat_does_not_fall_back_to_legacy_exhausted_count() {
        let snapshot = normalize(json!({
            "quota_snapshots": {"chat": {"unlimited": true}},
            "monthly_quotas": {"chat": 50},
            "limited_user_quotas": {"chat": 0}
        }))
        .unwrap();
        assert!(snapshot.secondary.is_none());
        assert!(!snapshot.has_quota());
    }

    #[test]
    fn missing_or_malformed_quota_is_an_error_not_zero_usage() {
        for value in [
            json!({}),
            json!({"copilot_plan": "business", "quota_snapshots": {}}),
            json!({"quota_snapshots": {"premium_interactions": {}}}),
            json!({"quota_snapshots": {"chat": {"entitlement": -2, "remaining": 1}}}),
            json!({"quota_snapshots": {"chat": {"entitlement": "NaN", "remaining": 1}}}),
            json!({"quota_snapshots": {"chat": {"percent_remaining": "infinity"}}}),
            json!({"quota_snapshots": {"chat": {"entitlement": 50}}}),
        ] {
            assert!(
                matches!(normalize(value.clone()), Err(CautError::ParseResponse(_))),
                "accepted invalid quota: {value}"
            );
        }
    }

    #[test]
    fn overages_and_extra_credits_are_clamped_to_displayable_percentages() {
        for (remaining, expected) in [(-10.0, 100.0), (150.0, 0.0)] {
            let snapshot = normalize(json!({
                "quota_snapshots": {
                    "premium_interactions": {"entitlement": 100, "remaining": remaining}
                }
            }))
            .unwrap();
            assert_used(snapshot.primary.as_ref().unwrap(), expected);
        }
    }

    #[test]
    fn absent_or_invalid_reset_does_not_invent_a_deadline() {
        let snapshot = normalize(json!({
            "quota_reset_date": "not-a-date",
            "quota_snapshots": {"chat": {"percent_remaining": 50}}
        }))
        .unwrap();
        assert_eq!(snapshot.secondary.unwrap().resets_at, None);
    }

    #[test]
    fn quota_reset_at_accepts_text_and_numeric_timestamps() {
        let expected = DateTime::parse_from_rfc3339("2027-01-03T02:03:04Z")
            .unwrap()
            .with_timezone(&Utc);
        for reset_at in [
            json!("2027-01-03T02:03:04Z"),
            json!("2027-01-03T03:03:04+01:00"),
            json!(expected.timestamp()),
            json!(expected.timestamp_millis()),
            json!(expected.timestamp().to_string()),
            json!(expected.timestamp_millis().to_string()),
        ] {
            let snapshot = normalize(json!({
                "quota_reset_date_utc": "2027-01-01T00:00:00Z",
                "quota_snapshots": {
                    "premium_interactions": {
                        "percent_remaining": 92.5,
                        "quota_reset_at": reset_at,
                        "reset_date": "2027-01-02"
                    }
                }
            }))
            .unwrap();
            let primary = snapshot.primary.unwrap();
            assert_used(&primary, 7.5);
            assert_eq!(primary.resets_at, Some(expected), "reset: {reset_at}");
        }
    }

    #[test]
    fn unusable_quota_reset_at_preserves_reset_fallbacks() {
        for reset_at in [
            None,
            Some(json!(null)),
            Some(json!(0)),
            Some(json!(0.0)),
            Some(json!(-1)),
            Some(json!("0")),
            Some(json!("")),
            Some(json!("not-a-date")),
            Some(json!(false)),
            Some(json!([])),
            Some(json!({})),
            Some(json!(u64::MAX)),
        ] {
            let mut value = json!({
                "quota_reset_date_utc": "2027-01-01T05:00:00Z",
                "quota_reset_date": "2027-01-01",
                "quota_snapshots": {
                    "premium_interactions": {
                        "percent_remaining": 92.5,
                        "reset_date": "2027-01-02"
                    }
                }
            });
            if let Some(reset_at) = &reset_at {
                value["quota_snapshots"]["premium_interactions"]["quota_reset_at"] =
                    reset_at.clone();
            }
            for (field, expected) in [
                (None, Some("2027-01-02T00:00:00Z")),
                (Some("reset_date"), Some("2027-01-01T05:00:00Z")),
                (Some("quota_reset_date_utc"), Some("2027-01-01T00:00:00Z")),
                (Some("quota_reset_date"), None),
            ] {
                match field {
                    Some("reset_date") => {
                        value["quota_snapshots"]["premium_interactions"]["reset_date"] =
                            json!("not-a-date");
                    }
                    Some(field) => value[field] = json!("not-a-date"),
                    None => {}
                }
                let snapshot = normalize(value.clone()).unwrap();
                let primary = snapshot.primary.unwrap();
                assert_used(&primary, 7.5);
                assert_eq!(
                    primary.resets_at,
                    expected.map(|text| {
                        DateTime::parse_from_rfc3339(text)
                            .unwrap()
                            .with_timezone(&Utc)
                    }),
                    "reset: {reset_at:?}, invalidated field: {field:?}"
                );
            }
        }
    }

    #[test]
    fn endpoint_preserves_configured_api_prefix_and_rejects_embedded_secrets() {
        let mut ctx = FetchContext::default();
        assert_eq!(
            usage_endpoint(&ctx).unwrap().as_str(),
            "https://api.github.com/copilot_internal/user"
        );
        ctx.api_base = Some("https://example.ghe.com/api/v3/".to_owned());
        assert_eq!(
            usage_endpoint(&ctx).unwrap().as_str(),
            "https://example.ghe.com/api/v3/copilot_internal/user"
        );
        for base in [
            "https://secret-token@example.com",
            "https://example.com?token=secret-token",
            "https://example.com#secret-token",
            "file:///private/secret-token",
        ] {
            ctx.api_base = Some(base.to_owned());
            let error = usage_endpoint(&ctx).unwrap_err().to_string();
            assert!(!error.contains("secret-token"));
        }
    }

    #[test]
    fn ambient_github_cli_credentials_are_only_used_for_the_official_api() {
        assert!(validate_github_cli_host(&Url::parse(API_BASE).unwrap()).is_ok());
        for endpoint in [
            "https://example.com/copilot_internal/user",
            "http://api.github.com/copilot_internal/user",
            "https://api.github.com:8443/copilot_internal/user",
            "http://127.0.0.1:1234/copilot_internal/user",
        ] {
            assert!(validate_github_cli_host(&Url::parse(endpoint).unwrap()).is_err());
        }
    }

    #[test]
    fn credential_scope_uses_validated_request_inputs() {
        let bare = FetchContext::with_account("work", "private-copilot-token");
        let first = credential_fingerprint(&bare).unwrap();
        assert_eq!(first.len(), 64);
        assert!(!first.contains("private-copilot-token"));
        for token in [
            "  Bearer private-copilot-token ",
            "token private-copilot-token",
        ] {
            let same = FetchContext::with_account("work", token);
            assert_eq!(
                credential_fingerprint(&same).as_deref(),
                Some(first.as_str())
            );
        }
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

    struct EnvGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            assert!(crate::test_utils::env_lock_held());
            let previous = std::env::var_os(name);
            // SAFETY: the shared test environment lock is held, and Drop
            // restores the prior value before that lock is released.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(name, value);
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            #[allow(unsafe_code)]
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    #[test]
    fn selected_account_precedes_documented_environment_order() {
        let _env = crate::test_utils::lock_env();
        let _copilot = EnvGuard::set("COPILOT_GITHUB_TOKEN", "copilot-env");
        let _gh = EnvGuard::set("GH_TOKEN", "gh-env");
        let _github = EnvGuard::set("GITHUB_TOKEN", "github-env");
        let local = FetchContext::default();
        let selected = FetchContext::with_account("work", "selected");
        assert_eq!(direct_token(&selected).as_deref(), Some("selected"));
        assert_eq!(direct_token(&local).as_deref(), Some("copilot-env"));
        {
            let _empty_copilot = EnvGuard::set("COPILOT_GITHUB_TOKEN", "");
            assert_eq!(direct_token(&local).as_deref(), Some("gh-env"));
            let _empty_gh = EnvGuard::set("GH_TOKEN", "  ");
            assert_eq!(direct_token(&local).as_deref(), Some("github-env"));
        }
        let empty = FetchContext::with_account("empty", "");
        assert_eq!(direct_token(&empty).as_deref(), Some(""));
        assert!(normalize_token(&direct_token(&empty).unwrap()).is_err());
    }

    #[tokio::test]
    async fn pipeline_fetches_selected_account_with_project_user_agent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/user"))
            .and(header("authorization", "token selected-token"))
            .and(header("accept", "application/json"))
            .and(header("x-github-api-version", API_VERSION))
            .and(header(
                "user-agent",
                format!("caut/{}", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(paid_response()))
            .expect(1)
            .mount(&server)
            .await;
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Copilot,
            SourceMode::Api,
            &context(&server),
        )
        .await;
        assert_eq!(outcome.source_label, "api");
        assert_eq!(outcome.attempts.len(), 1);
        assert_eq!(outcome.attempts[0].strategy_id, STRATEGY_API);
        let snapshot = outcome.result.unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 25.0);
    }

    #[tokio::test]
    async fn pipeline_parses_business_quota_with_zero_reset_timestamps() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(business_response()))
            .expect(1)
            .mount(&server)
            .await;
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Copilot,
            SourceMode::Api,
            &context(&server),
        )
        .await;
        let snapshot = outcome.result.unwrap();
        let primary = snapshot.primary.as_ref().unwrap();
        assert_used(primary, 7.5);
        assert_eq!(primary.window_minutes, None);
        assert_eq!(
            primary.resets_at,
            Some(
                DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        // Unlimited chat/completions must not become finite or exhausted quotas.
        assert!(snapshot.secondary.is_none());
        assert!(snapshot.tertiary.is_none());
        assert_eq!(snapshot.scoped.len(), 1);
        assert_eq!(
            snapshot.scoped[0].kind.as_deref(),
            Some("premium_interactions")
        );
        assert_eq!(snapshot.scoped[0].window, *primary);
        assert_eq!(snapshot.identity.unwrap().plan(), Some("business"));
    }

    #[tokio::test]
    async fn auth_and_service_errors_are_classified_without_echoing_secrets() {
        for status in [401, 403, 404, 500, 503] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/copilot_internal/user"))
                .respond_with(ResponseTemplate::new(status).set_body_string("secret-marker"))
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch(STRATEGY_API, &context(&server)).await.unwrap_err();
            assert!(!error.to_string().contains("secret-marker"));
            if status == 401 || status == 403 {
                assert!(matches!(error, CautError::AuthInvalid { .. }));
            } else {
                assert!(matches!(
                    error,
                    CautError::ProviderApiError { status_code: Some(code), .. }
                        if code == status
                ));
            }
        }
    }

    #[tokio::test]
    async fn rate_limits_preserve_retry_after_and_support_github_403() {
        for status in [403, 429] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/copilot_internal/user"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "42")
                        .insert_header("x-ratelimit-remaining", "0")
                        .set_body_string("secret-marker"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch(STRATEGY_API, &context(&server)).await.unwrap_err();
            assert!(matches!(error, CautError::RateLimited { .. }));
            assert_eq!(error.retry_after(), Some(Duration::from_secs(42)));
            assert!(!error.to_string().contains("secret-marker"));
        }
    }

    #[tokio::test]
    async fn malformed_success_is_not_cached_as_a_zero_usage_result() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/user"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"quota_snapshots":{"chat":{"percent_remaining":"secret-marker"}}}"#,
            ))
            .mount(&server)
            .await;
        let error = fetch(STRATEGY_API, &context(&server)).await.unwrap_err();
        assert!(matches!(error, CautError::ParseResponse(_)));
        assert!(!error.to_string().contains("secret-marker"));
    }

    #[tokio::test]
    async fn invalid_selected_token_fails_before_any_request() {
        let server = MockServer::start().await;
        let mut ctx = context(&server);
        ctx.account_token = Some("secret-marker\ninvalid".to_owned());
        let error = fetch(STRATEGY_API, &ctx).await.unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(!error.to_string().contains("secret-marker"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn github_cli_fallback_requests_exact_host_and_sanitizes_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("gh-fixture");
        std::fs::write(
            &program,
            "#!/bin/sh\n[ \"$1 $2 $3 $4\" = 'auth token --hostname github.com' ] || exit 1\nprintf 'cli-token\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(github_cli_token(&program).await.unwrap(), "cli-token");

        let failing = dir.path().join("gh-failure");
        std::fs::write(
            &failing,
            "#!/bin/sh\nprintf 'secret-marker\\n' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = github_cli_token(&failing).await.unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(!error.to_string().contains("secret-marker"));
    }
}
