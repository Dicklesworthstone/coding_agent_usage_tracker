//! Cursor dashboard quotas and on-demand spending, using a supplied session cookie.
//!
//! Contracts are documented in the upstream `CodexBar` Cursor provider:
//! <https://github.com/steipete/CodexBar/blob/main/docs/cursor.md>.
//! Cursor distinguishes legacy monthly pools from explicitly unified weekly
//! allowances: <https://cursor.com/help/models-and-usage/usage-limits>.
//! Money fields are cents; percentage fields already use percentage points.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{ACCEPT, COOKIE, HeaderValue, ORIGIN, RETRY_AFTER};
use reqwest::{Client, Method, RequestBuilder, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{
    ProviderCostSnapshot, ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const API_BASE: &str = "https://cursor.com";
const COOKIE_ENV_VARS: &[&str] = &["CURSOR_COOKIE_HEADER", "CURSOR_COOKIE"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const OPTIONAL_BUDGET: Duration = Duration::from_secs(2);
const COMPLETION_MARGIN: Duration = Duration::from_millis(50);

/// Create the cookie-authenticated dashboard strategy.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Cursor,
        vec![FetchStrategy {
            id: "cursor-web",
            kind: FetchKind::Web,
            // Resolve once in fetch so missing/invalid cookies produce a useful
            // authentication error without repeated keyring access.
            is_available: |_| true,
            should_fallback: |_| false,
        }],
    )
}

fn resolve_cookie(ctx: &FetchContext) -> Option<String> {
    ctx.account_token
        .clone()
        .or_else(|| common::env_secret(COOKIE_ENV_VARS))
        .or_else(|| common::keyring_secret(Provider::Cursor))
}

/// Fingerprint the exact normalized cookie the fetcher would use.
///
/// Explicit empty or invalid accounts disable caching instead of falling back
/// to another login. Only a digest leaves this module; the usage cache adds
/// the source, endpoint and selected account to its scope separately.
#[must_use]
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let cookie = cookie_header(&resolve_cookie(ctx)?).ok()?;
    Some(hex::encode(Sha256::digest(cookie.as_bytes())))
}

fn invalid_cookie() -> CautError {
    CautError::AuthInvalid {
        provider: "cursor".to_string(),
        reason:
            "expected a nonempty Cursor session cookie or Cookie header without control characters"
                .to_string(),
    }
}

fn cookie_header(raw: &str) -> Result<HeaderValue> {
    let trimmed = raw.trim();
    let trimmed = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cookie:"))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(invalid_cookie());
    }
    let normalized = if trimmed.contains('=') {
        let mut has_value = false;
        for pair in trimmed.split(';').filter(|pair| !pair.trim().is_empty()) {
            let (name, value) = pair.trim().split_once('=').ok_or_else(invalid_cookie)?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            {
                return Err(invalid_cookie());
            }
            has_value |= !value.trim().is_empty();
        }
        if !has_value {
            return Err(invalid_cookie());
        }
        trimmed.to_string()
    } else {
        if trimmed.chars().any(char::is_whitespace) || trimmed.contains(';') {
            return Err(invalid_cookie());
        }
        format!("WorkosCursorSessionToken={trimmed}")
    };
    let mut header = HeaderValue::from_str(&normalized).map_err(|_| invalid_cookie())?;
    header.set_sensitive(true);
    Ok(header)
}

struct CursorClient {
    client: Client,
    base: Url,
    cookie: HeaderValue,
}

impl CursorClient {
    fn new(ctx: &FetchContext) -> Result<Self> {
        let invalid_base = || {
            CautError::Config(
                "Cursor api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                    .to_string(),
            )
        };
        let base = Url::parse(ctx.api_base.as_deref().unwrap_or(API_BASE).trim())
            .map_err(|_| invalid_base())?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(invalid_base());
        }
        let raw_cookie = resolve_cookie(ctx).ok_or_else(|| {
            common::missing_credential(
                Provider::Cursor,
                "set CURSOR_COOKIE_HEADER or add a Cursor cookie token account",
            )
        })?;
        let cookie = cookie_header(&raw_cookie)?;
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("caut/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| CautError::Network(error.without_url().to_string()))?;
        Ok(Self {
            client,
            base,
            cookie,
        })
    }

    fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> RequestBuilder {
        let mut url = self.base.clone();
        url.set_path(&format!("{}{path}", self.base.path().trim_end_matches('/')));
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query.iter().copied());
        }
        let post = method == Method::POST;
        let mut request = self
            .client
            .request(method, url)
            .header(ACCEPT, "application/json")
            .header(COOKIE, self.cookie.clone());
        if post {
            request = request
                .header(ORIGIN, self.base.origin().ascii_serialization())
                .json(&serde_json::json!({}));
        }
        request
    }
}

fn parse_error(message: &str) -> CautError {
    CautError::ParseResponse(format!("Cursor: {message}"))
}

fn transport_error(error: reqwest::Error, timeout: Duration) -> CautError {
    if error.is_timeout() {
        CautError::TimeoutWithProvider {
            provider: "cursor".to_string(),
            seconds: timeout.as_secs(),
        }
    } else {
        common::map_send_error(Provider::Cursor, &error.without_url())
    }
}

fn retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    value
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            DateTime::parse_from_rfc2822(value).ok().map(|at| {
                (at.with_timezone(&Utc) - now)
                    .to_std()
                    .unwrap_or(Duration::ZERO)
            })
        })
}

async fn send_json<T: DeserializeOwned>(request: RequestBuilder, timeout: Duration) -> Result<T> {
    let response = request
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| transport_error(error, timeout))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CautError::RateLimited {
            provider: "cursor".to_string(),
            retry_after: response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| retry_after(value, Utc::now())),
            message: "Cursor dashboard rate limit exceeded".to_string(),
        });
    }
    if status.is_redirection() {
        return Err(CautError::AuthInvalid {
            provider: "cursor".to_string(),
            reason: "dashboard redirected; sign in to cursor.com and replace the session cookie"
                .to_string(),
        });
    }
    if !status.is_success() {
        // Provider error bodies can echo cookies; never copy them into errors.
        return Err(common::status_error(Provider::Cursor, status, ""));
    }
    response.json().await.map_err(|error| {
        if error.is_decode() {
            parse_error("invalid dashboard JSON response")
        } else {
            transport_error(error, timeout)
        }
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    billing_cycle_start: Option<String>,
    billing_cycle_end: Option<String>,
    membership_type: Option<String>,
    limit_type: Option<String>,
    is_unlimited: Option<bool>,
    individual_usage: Option<IndividualUsage>,
    team_usage: Option<TeamUsage>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndividualUsage {
    plan: Option<PlanUsage>,
    overall: Option<Budget>,
    on_demand: Option<Budget>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamUsage {
    pooled: Option<Budget>,
    on_demand: Option<Budget>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanUsage {
    used: Option<f64>,
    limit: Option<f64>,
    total_percent_used: Option<f64>,
    auto_percent_used: Option<f64>,
    api_percent_used: Option<f64>,
}

#[derive(Default, Deserialize)]
struct Budget {
    used: Option<f64>,
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct UserInfo {
    email: Option<String>,
    sub: Option<String>,
}

#[derive(Deserialize)]
struct LegacyUsage {
    #[serde(rename = "gpt-4")]
    requests: Option<RequestQuota>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestQuota {
    num_requests: Option<f64>,
    num_requests_total: Option<f64>,
    max_request_usage: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WeeklyUsage {
    is_unified: Option<bool>,
    included_limit_zero: Option<bool>,
    has_non_zero_included_limit: Option<bool>,
    next_reset_timestamp_utc: Option<String>,
    usage_percent: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnifiedUsage {
    availability: Option<String>,
    monthly_usage: Option<MonthlyUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MonthlyUsage {
    used_cents: Option<f64>,
    limit_cents: Option<f64>,
    period_start: Option<String>,
    resets_at: Option<String>,
}

#[derive(Default)]
struct Supplemental {
    user: Option<UserInfo>,
    weekly: Option<WeeklyUsage>,
    legacy: Option<LegacyUsage>,
    unified: Option<UnifiedUsage>,
}

impl Summary {
    fn validate(&self) -> Result<()> {
        if self.membership_type.is_none()
            && self.individual_usage.is_none()
            && self.team_usage.is_none()
            && self.is_unlimited.is_none()
        {
            return Err(parse_error(
                "usage summary contains no account or usage data",
            ));
        }
        if let Some(plan) = self
            .individual_usage
            .as_ref()
            .and_then(|usage| usage.plan.as_ref())
        {
            for value in [
                plan.used,
                plan.limit,
                plan.total_percent_used,
                plan.auto_percent_used,
                plan.api_percent_used,
            ] {
                validate_number(value)?;
            }
        }
        let individual = self.individual_usage.as_ref();
        let team = self.team_usage.as_ref();
        for budget in [
            individual.and_then(|usage| usage.overall.as_ref()),
            individual.and_then(|usage| usage.on_demand.as_ref()),
            team.and_then(|usage| usage.pooled.as_ref()),
            team.and_then(|usage| usage.on_demand.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            validate_number(budget.used)?;
            validate_number(budget.limit)?;
        }
        Ok(())
    }

    fn unified_personal(&self) -> bool {
        self.membership_type
            .as_deref()
            .is_some_and(|membership| membership.to_ascii_lowercase().starts_with("unified_"))
            && self
                .limit_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("user"))
    }
}

fn validate_number(value: Option<f64>) -> Result<()> {
    if value.is_some_and(|value| !value.is_finite() || value < 0.0) {
        return Err(parse_error("usage values must be finite and nonnegative"));
    }
    Ok(())
}

fn percent(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let used = used.filter(|value| value.is_finite() && *value >= 0.0)?;
    let limit = limit.filter(|value| value.is_finite() && *value > 0.0)?;
    Some((used / limit * 100.0).clamp(0.0, 100.0))
}

fn date(value: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

async fn optional_json<T: DeserializeOwned>(
    request: RequestBuilder,
    deadline: Instant,
) -> Option<T> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    tokio::time::timeout_at(deadline, send_json(request, remaining))
        .await
        .ok()?
        .ok()
}

async fn supplemental(
    client: &CursorClient,
    summary: &Summary,
    ctx: &FetchContext,
) -> Supplemental {
    let now = Instant::now();
    let budget = ctx.deadline.map_or(OPTIONAL_BUDGET, |deadline| {
        deadline
            .saturating_duration_since(now)
            .saturating_sub(COMPLETION_MARGIN)
            .min(OPTIONAL_BUDGET)
    });
    if budget.is_zero() {
        return Supplemental::default();
    }
    let deadline = now + budget;
    let (user, weekly, unified) = tokio::join!(
        optional_json(client.request(Method::GET, "/api/auth/me", &[]), deadline),
        optional_json(
            client.request(Method::POST, "/api/dashboard/get-sand-usage-status", &[]),
            deadline
        ),
        async {
            if summary.unified_personal() {
                optional_json(
                    client.request(
                        Method::GET,
                        "/api/dashboard/v2/usage-status",
                        &[("scope", "user")],
                    ),
                    deadline,
                )
                .await
            } else {
                None
            }
        },
    );
    let mut supplemental = Supplemental {
        user,
        weekly,
        unified,
        ..Supplemental::default()
    };
    if !summary.unified_personal()
        && let Some(user) = supplemental
            .user
            .as_ref()
            .and_then(|user| user.sub.as_deref())
            .filter(|user| !user.trim().is_empty())
    {
        supplemental.legacy = optional_json(
            client.request(Method::GET, "/api/usage", &[("user", user)]),
            deadline,
        )
        .await;
    }
    supplemental
}

fn budget_cost(
    budget: &Budget,
    reset: Option<DateTime<Utc>>,
    team: bool,
    now: DateTime<Utc>,
) -> Option<ProviderCostSnapshot> {
    let used = budget.used?;
    let limit = budget.limit.unwrap_or(0.0);
    if used == 0.0 && limit == 0.0 {
        return None;
    }
    Some(ProviderCostSnapshot {
        used: used / 100.0,
        limit: limit / 100.0,
        currency_code: "USD".to_string(),
        period: Some(
            if team {
                "Billing cycle (team)"
            } else {
                "Billing cycle"
            }
            .to_string(),
        ),
        resets_at: reset,
        updated_at: now,
    })
}

fn unified_cost(usage: &UnifiedUsage, now: DateTime<Utc>) -> Option<ProviderCostSnapshot> {
    if usage.availability.as_deref() != Some("available") {
        return None;
    }
    let monthly = usage.monthly_usage.as_ref()?;
    let used = monthly
        .used_cents
        .filter(|value| value.is_finite() && *value >= 0.0)?;
    let limit = monthly
        .limit_cents
        .filter(|value| value.is_finite() && *value >= 0.0)?;
    let start = date(monthly.period_start.as_deref())?;
    let reset = date(monthly.resets_at.as_deref())?;
    if start > now || now >= reset {
        return None;
    }
    Some(ProviderCostSnapshot {
        used: used / 100.0,
        limit: limit / 100.0,
        currency_code: "USD".to_string(),
        period: Some("Monthly".to_string()),
        resets_at: Some(reset),
        updated_at: now,
    })
}

fn shared_weekly(weekly: &WeeklyUsage, now: DateTime<Utc>) -> Option<RateWindow> {
    let has_allowance = weekly
        .included_limit_zero
        .map(|zero| !zero)
        .or(weekly.has_non_zero_included_limit);
    if weekly.is_unified != Some(true) || has_allowance != Some(true) {
        return None;
    }
    let used = weekly
        .usage_percent
        .filter(|value| value.is_finite() && *value >= 0.0)?;
    let reset = date(weekly.next_reset_timestamp_utc.as_deref()).filter(|reset| *reset > now)?;
    Some(RateWindow {
        used_percent: used.clamp(0.0, 100.0),
        window_minutes: Some(10_080),
        resets_at: Some(reset),
        reset_description: Some("Shared weekly allowance".to_string()),
    })
}

fn monthly_window(summary: &Summary, used: f64) -> RateWindow {
    let start = date(summary.billing_cycle_start.as_deref());
    let reset = date(summary.billing_cycle_end.as_deref());
    let minutes = start.zip(reset).and_then(|(start, reset)| {
        i32::try_from((reset - start).num_minutes())
            .ok()
            .filter(|minutes| *minutes > 0)
    });
    RateWindow {
        used_percent: used.clamp(0.0, 100.0),
        window_minutes: minutes,
        resets_at: reset,
        reset_description: None,
    }
}

fn monthly_snapshot(summary: &Summary, now: DateTime<Utc>) -> UsageSnapshot {
    let individual = summary.individual_usage.as_ref();
    let plan = individual.and_then(|usage| usage.plan.as_ref());
    let overall = individual.and_then(|usage| usage.overall.as_ref());
    let pooled = summary
        .team_usage
        .as_ref()
        .and_then(|usage| usage.pooled.as_ref());
    let window = |used: f64| monthly_window(summary, used);
    // A reported unlimited plan with no finite cap does not become 0% used.
    // Explicit finite caps remain meaningful even on an Enterprise plan that
    // also has an isUnlimited flag for other usage.
    let plan = plan.filter(|plan| {
        summary.is_unlimited != Some(true) || plan.limit.is_some_and(|limit| limit > 0.0)
    });
    let personal = plan
        .and_then(|plan| {
            plan.total_percent_used
                .or_else(|| percent(plan.used, plan.limit))
        })
        .or_else(|| overall.and_then(|budget| percent(budget.used, budget.limit)));
    let pool = pooled.and_then(|budget| percent(budget.used, budget.limit));
    let mut snapshot = UsageSnapshot {
        primary: personal.or(pool).map(window),
        secondary: plan.and_then(|plan| plan.auto_percent_used).map(window),
        tertiary: plan.and_then(|plan| plan.api_percent_used).map(window),
        updated_at: now,
        identity: Some(ProviderIdentity {
            login_method: summary
                .membership_type
                .as_deref()
                .map(str::trim)
                .filter(|membership| !membership.is_empty())
                .map(|membership| format!("Cursor {membership}")),
            ..ProviderIdentity::default()
        }),
        ..UsageSnapshot::empty()
    };
    if personal.is_some()
        && let Some(pool) = pool
    {
        snapshot.scoped.push(ScopedWindow {
            label: "Team pool".to_string(),
            kind: Some("shared_pool".to_string()),
            severity: None,
            is_active: false,
            window: window(pool),
        });
    }
    snapshot
}

fn legacy_window(summary: &Summary, usage: &LegacyUsage) -> Option<RateWindow> {
    let quota = usage.requests.as_ref()?;
    let used = quota.num_requests_total.or(quota.num_requests)?;
    let limit = quota.max_request_usage?;
    if used.fract() != 0.0 || limit.fract() != 0.0 {
        return None;
    }
    Some(RateWindow {
        reset_description: Some(format!("{used:.0} / {limit:.0} requests")),
        ..monthly_window(summary, percent(Some(used), Some(limit))?)
    })
}

fn provider_cost(
    summary: &Summary,
    extra: &Supplemental,
    now: DateTime<Utc>,
) -> Option<ProviderCostSnapshot> {
    let reset = date(summary.billing_cycle_end.as_deref());
    let personal_cost = summary
        .individual_usage
        .as_ref()
        .and_then(|usage| usage.on_demand.as_ref())
        .and_then(|budget| budget_cost(budget, reset, false, now));
    let team_cost = summary
        .team_usage
        .as_ref()
        .and_then(|usage| usage.on_demand.as_ref())
        .and_then(|budget| budget_cost(budget, reset, true, now));
    extra
        .unified
        .as_ref()
        .filter(|_| summary.unified_personal())
        .and_then(|usage| unified_cost(usage, now))
        .or_else(|| {
            personal_cost
                .as_ref()
                .filter(|cost| cost.limit > 0.0)
                .cloned()
        })
        .or_else(|| team_cost.as_ref().filter(|cost| cost.limit > 0.0).cloned())
        .or(personal_cost)
        .or(team_cost)
}

fn project(summary: &Summary, extra: &Supplemental, now: DateTime<Utc>) -> UsageSnapshot {
    let mut snapshot = monthly_snapshot(summary, now);
    if let Some(identity) = snapshot.identity.as_mut() {
        identity.account_email = extra
            .user
            .as_ref()
            .and_then(|user| user.email.as_deref())
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_string);
    }
    // Explicit request quotas take precedence over the unified weekly pool.
    // A unified pool replaces obsolete monthly Auto/API breakdowns, while a
    // separately reported finite team pool remains an independent constraint.
    let primary = extra
        .legacy
        .as_ref()
        .and_then(|usage| legacy_window(summary, usage))
        .or_else(|| {
            extra
                .weekly
                .as_ref()
                .and_then(|weekly| shared_weekly(weekly, now))
        });
    if let Some(primary) = primary {
        snapshot.primary = Some(primary);
        snapshot.secondary = None;
        snapshot.tertiary = None;
    }
    snapshot.provider_cost = provider_cost(summary, extra, now);
    snapshot
}

/// Fetch selected-cookie usage without reading browser or editor credentials.
///
/// # Errors
/// Returns authentication, transport, response, or configuration errors. Optional
/// identity and supplemental quotas cannot invalidate a valid usage summary.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "cursor-web" {
        return Err(super::unknown_strategy(Provider::Cursor, strategy_id));
    }
    let client = CursorClient::new(ctx)?;
    let timeout = ctx.deadline.map_or(REQUEST_TIMEOUT, |deadline| {
        deadline
            .saturating_duration_since(Instant::now())
            .min(REQUEST_TIMEOUT)
    });
    if timeout.is_zero() {
        return Err(CautError::TimeoutWithProvider {
            provider: "cursor".to_string(),
            seconds: 0,
        });
    }
    let summary: Summary = send_json(
        client.request(Method::GET, "/api/usage-summary", &[]),
        timeout,
    )
    .await?;
    summary.validate()?;
    let extra = supplemental(&client, &summary, ctx).await;
    Ok(project(&summary, &extra, Utc::now()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use serde_json::{Value, json};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn now() -> DateTime<Utc> {
        date(Some("2026-11-15T12:00:00Z")).unwrap()
    }

    fn modern_summary() -> Value {
        json!({
            "billingCycleStart": "2026-11-01T00:00:00Z",
            "billingCycleEnd": "2026-12-01T00:00:00Z",
            "membershipType": "pro",
            "individualUsage": {
                "plan": {
                    "used": 86,
                    "limit": 2000,
                    "totalPercentUsed": 0.441_025_641_025_641,
                    "autoPercentUsed": 0.36,
                    "apiPercentUsed": 0.711_111_111_111_111_1,
                    "breakdown": { "total": 86 }
                },
                "onDemand": { "used": 125, "limit": 1000 }
            }
        })
    }

    fn summary(value: Value) -> Summary {
        let summary: Summary = serde_json::from_value(value).unwrap();
        summary.validate().unwrap();
        summary
    }

    fn normalize(value: Value, extra: &Supplemental) -> UsageSnapshot {
        project(&summary(value), extra, now())
    }

    fn assert_near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    fn assert_used(window: &RateWindow, expected: f64) {
        assert_near(window.used_percent, expected);
    }

    fn context(server: &MockServer) -> FetchContext {
        FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("selected", "WorkosCursorSessionToken=selected-cookie")
        }
    }

    fn weekly() -> WeeklyUsage {
        serde_json::from_value(json!({
            "isUnified": true,
            "includedLimitZero": false,
            "nextResetTimestampUtc": "2026-11-20T00:00:00Z",
            "usagePercent": 37
        }))
        .unwrap()
    }

    #[test]
    fn supports_auto_and_web_without_advertising_api_key_auth() {
        let plan = fetch_plan();
        for mode in [SourceMode::Auto, SourceMode::Web] {
            let strategies = plan.for_mode(mode);
            assert_eq!(strategies.len(), 1);
            assert_eq!(strategies[0].id, "cursor-web");
            assert_eq!(strategies[0].kind, FetchKind::Web);
        }
        for mode in [
            SourceMode::Api,
            SourceMode::Cli,
            SourceMode::OAuth,
            SourceMode::Local,
        ] {
            assert!(plan.for_mode(mode).is_empty());
        }
    }

    #[test]
    fn cookie_auth_normalizes_headers_and_marks_secrets_sensitive() {
        for (input, expected) in [
            (
                "raw-session-token",
                "WorkosCursorSessionToken=raw-session-token",
            ),
            (
                " Cookie: WorkosCursorSessionToken=user%3A%3Atoken; theme=dark ",
                "WorkosCursorSessionToken=user%3A%3Atoken; theme=dark",
            ),
            (
                "COOKIE: WorkosCursorSessionToken=session==",
                "WorkosCursorSessionToken=session==",
            ),
        ] {
            let value = cookie_header(input).unwrap();
            assert_eq!(value.to_str().unwrap(), expected);
            assert!(value.is_sensitive());
            assert!(!format!("{value:?}").contains("session-token"));
        }
        for invalid in [
            "",
            "Cookie: ",
            "WorkosCursorSessionToken=",
            "Cookie: =secret",
            "bad name=secret",
            "raw token",
            "name=secret\r\nInjected: value",
            "name=secret; invalid",
        ] {
            let error = cookie_header(invalid).unwrap_err();
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("secret"));
        }
    }

    struct EnvGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            assert!(crate::test_utils::env_lock_held());
            let previous = std::env::var_os(name);
            // SAFETY: the shared environment lock is held until after Drop
            // restores the previous value.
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
    fn selected_cookie_including_empty_precedes_environment() {
        let _env = crate::test_utils::lock_env();
        let _header = EnvGuard::set("CURSOR_COOKIE_HEADER", "preferred-cookie");
        let _cookie = EnvGuard::set("CURSOR_COOKIE", "fallback-cookie");
        assert_eq!(
            resolve_cookie(&FetchContext::default()).as_deref(),
            Some("preferred-cookie")
        );
        {
            let _empty_header = EnvGuard::set("CURSOR_COOKIE_HEADER", " ");
            assert_eq!(
                resolve_cookie(&FetchContext::default()).as_deref(),
                Some("fallback-cookie")
            );
        }
        let selected = FetchContext::with_account("work", "selected-cookie");
        assert_eq!(
            resolve_cookie(&selected).as_deref(),
            Some("selected-cookie")
        );
        let empty = FetchContext::with_account("work", " ");
        assert_eq!(resolve_cookie(&empty).as_deref(), Some(" "));
        assert!(matches!(
            CursorClient::new(&empty),
            Err(CautError::AuthInvalid { .. })
        ));
    }

    #[test]
    fn credential_fingerprint_uses_normalized_cookie_and_rejects_invalid_accounts() {
        let raw = FetchContext::with_account("work", "private-cookie");
        let header =
            FetchContext::with_account("work", "Cookie: WorkosCursorSessionToken=private-cookie");
        let fingerprint = credential_fingerprint(&raw).unwrap();
        assert_eq!(fingerprint.len(), 64);
        assert!(!fingerprint.contains("private-cookie"));
        assert_eq!(credential_fingerprint(&header).unwrap(), fingerprint);
        let rotated = FetchContext::with_account("work", "rotated-cookie");
        assert_ne!(credential_fingerprint(&rotated).unwrap(), fingerprint);
        for invalid in [
            "",
            " ",
            "WorkosCursorSessionToken=",
            "name=value\r\nInjected: bad",
        ] {
            assert!(credential_fingerprint(&FetchContext::with_account("work", invalid)).is_none());
        }
    }

    #[test]
    fn custom_base_preserves_prefix_and_port_and_rejects_unsafe_urls() {
        let mut ctx = FetchContext {
            api_base: Some("http://localhost:8123/proxy/".to_string()),
            ..FetchContext::with_account("work", "cookie-value")
        };
        let client = CursorClient::new(&ctx).unwrap();
        let request = client
            .request(Method::POST, "/api/dashboard/get-sand-usage-status", &[])
            .build()
            .unwrap();
        assert_eq!(
            request.url().as_str(),
            "http://localhost:8123/proxy/api/dashboard/get-sand-usage-status"
        );
        assert_eq!(
            request.headers().get(ORIGIN).unwrap(),
            "http://localhost:8123"
        );
        assert!(request.headers().get(COOKIE).unwrap().is_sensitive());
        for invalid in [
            "not a URL",
            "file:///tmp/secret",
            "https://user:secret@example.com",
            "https://example.com/?secret=x",
            "https://example.com/#secret",
        ] {
            ctx.api_base = Some(invalid.to_string());
            let Err(error) = CursorClient::new(&ctx) else {
                panic!("accepted invalid api_base");
            };
            assert!(matches!(error, CautError::Config(_)));
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn dashboard_percentages_are_percentage_points_and_money_is_cents() {
        let snapshot = normalize(modern_summary(), &Supplemental::default());
        let primary = snapshot.primary.unwrap();
        assert_used(&primary, 0.441_025_641_025_641);
        assert_eq!(primary.window_minutes, Some(43_200));
        assert_eq!(primary.resets_at, date(Some("2026-12-01T00:00:00Z")));
        assert_used(snapshot.secondary.as_ref().unwrap(), 0.36);
        assert_used(snapshot.tertiary.as_ref().unwrap(), 0.711_111_111_111_111_1);
        let cost = snapshot.provider_cost.unwrap();
        assert_near(cost.used, 1.25);
        assert_near(cost.limit, 10.0);
        assert_eq!(cost.currency_code, "USD");
        assert_eq!(cost.resets_at, primary.resets_at);
        assert_eq!(
            snapshot.identity.unwrap().login_method.as_deref(),
            Some("Cursor pro")
        );
    }

    #[test]
    fn finite_caps_are_real_but_unknown_or_unlimited_usage_is_not_zero() {
        for plan in [
            json!({}),
            json!({"used": 0, "limit": null}),
            json!({"used": 0, "limit": 0}),
            json!({"limit": 100}),
        ] {
            let snapshot = normalize(
                json!({"membershipType": "pro", "individualUsage": {"plan": plan}}),
                &Supplemental::default(),
            );
            assert!(snapshot.primary.is_none());
        }
        let unlimited = normalize(
            json!({"isUnlimited": true, "individualUsage": {"plan": {"used": 0, "limit": null, "totalPercentUsed": 0}}}),
            &Supplemental::default(),
        );
        assert!(unlimited.primary.is_none());
        let finite = normalize(
            json!({"isUnlimited": true, "individualUsage": {"plan": {"used": 50000, "limit": 100_000}}}),
            &Supplemental::default(),
        );
        assert_used(finite.primary.as_ref().unwrap(), 50.0);
        let zero = normalize(
            json!({"membershipType": "free", "individualUsage": {"plan": {"used": 0, "limit": 100}}}),
            &Supplemental::default(),
        );
        assert_used(zero.primary.as_ref().unwrap(), 0.0);
    }

    #[test]
    fn partial_breakdowns_do_not_invent_a_total_or_a_calendar_month() {
        let snapshot = normalize(
            json!({"membershipType": "pro", "billingCycleEnd": "invalid", "individualUsage": {"plan": {"autoPercentUsed": 20, "apiPercentUsed": 80}}}),
            &Supplemental::default(),
        );
        assert!(snapshot.primary.is_none());
        let auto = snapshot.secondary.unwrap();
        assert_used(&auto, 20.0);
        assert_eq!(auto.resets_at, None);
        assert_eq!(auto.window_minutes, None);
        assert_used(snapshot.tertiary.as_ref().unwrap(), 80.0);
    }

    #[test]
    fn malformed_and_negative_usage_is_rejected_without_echoing_response_values() {
        assert!(
            serde_json::from_value::<Summary>(
                json!({"individualUsage": {"plan": {"used": "secret-value"}}})
            )
            .is_err()
        );
        for value in [
            json!({}),
            json!({"membershipType": "pro", "individualUsage": {"plan": {"used": -1, "limit": 100}}}),
            json!({"teamUsage": {"onDemand": {"used": 1, "limit": -2}}}),
        ] {
            let summary: Summary = serde_json::from_value(value).unwrap();
            assert!(summary.validate().is_err());
        }
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert!(validate_number(Some(invalid)).is_err());
            assert!(percent(Some(invalid), Some(100.0)).is_none());
        }
        assert_near(
            percent(Some(f64::MAX), Some(f64::MIN_POSITIVE)).unwrap(),
            100.0,
        );
    }

    #[test]
    fn enterprise_personal_and_shared_team_caps_stay_independent() {
        let value = json!({
            "membershipType": "enterprise", "isUnlimited": true,
            "individualUsage": {"overall": {"used": 7384, "limit": 10000}, "onDemand": {"used": 125, "limit": null}},
            "teamUsage": {"pooled": {"used": 7500, "limit": 10000}, "onDemand": {"used": 10000, "limit": 20000}}
        });
        let snapshot = normalize(value, &Supplemental::default());
        assert_used(snapshot.primary.as_ref().unwrap(), 73.84);
        assert_eq!(snapshot.scoped.len(), 1);
        assert_eq!(snapshot.scoped[0].label, "Team pool");
        assert_used(&snapshot.scoped[0].window, 75.0);
        let cost = snapshot.provider_cost.unwrap();
        assert_near(cost.used, 100.0);
        assert_near(cost.limit, 200.0);
        assert_eq!(cost.period.as_deref(), Some("Billing cycle (team)"));
        let team_only = normalize(
            json!({"teamUsage": {"pooled": {"used": 25, "limit": 100}}}),
            &Supplemental::default(),
        );
        assert_used(team_only.primary.as_ref().unwrap(), 25.0);
    }

    #[test]
    fn uncapped_team_spending_is_preserved_without_a_percentage() {
        for limit in [Value::Null, json!(0)] {
            let snapshot = normalize(
                json!({"teamUsage": {"onDemand": {"used": 350, "limit": limit}}}),
                &Supplemental::default(),
            );
            assert!(snapshot.primary.is_none());
            let cost = snapshot.provider_cost.unwrap();
            assert_near(cost.used, 3.5);
            assert_eq!(cost.used_percent(), None);
            assert_eq!(cost.period.as_deref(), Some("Billing cycle (team)"));
        }
    }

    #[test]
    fn legacy_request_quota_overrides_monthly_and_unified_weekly() {
        let extra = Supplemental {
            legacy: Some(serde_json::from_value(json!({"gpt-4": {"numRequests": 100, "numRequestsTotal": 347, "maxRequestUsage": 500}})).unwrap()),
            weekly: Some(weekly()),
            ..Supplemental::default()
        };
        let snapshot = normalize(modern_summary(), &extra);
        let primary = snapshot.primary.unwrap();
        assert_used(&primary, 69.4);
        assert_eq!(primary.window_minutes, Some(43_200));
        assert_eq!(
            primary.reset_description.as_deref(),
            Some("347 / 500 requests")
        );
        assert!(snapshot.secondary.is_none());
        assert!(snapshot.tertiary.is_none());
        for limit in [Value::Null, json!(0), json!(-1), json!(500.5)] {
            let invalid = Supplemental {
                legacy: Some(
                    serde_json::from_value(
                        json!({"gpt-4": {"numRequests": 10, "maxRequestUsage": limit}}),
                    )
                    .unwrap(),
                ),
                ..Supplemental::default()
            };
            let snapshot = normalize(modern_summary(), &invalid);
            assert_used(snapshot.primary.as_ref().unwrap(), 0.441_025_641_025_641);
            assert!(snapshot.secondary.is_some());
        }
    }

    #[test]
    fn unified_weekly_replaces_old_monthly_breakdown_and_keeps_team_pool() {
        let mut value = modern_summary();
        value["teamUsage"] = json!({"pooled": {"used": 75, "limit": 100}});
        let extra = Supplemental {
            weekly: Some(weekly()),
            ..Supplemental::default()
        };
        let snapshot = normalize(value, &extra);
        let primary = snapshot.primary.unwrap();
        assert_used(&primary, 37.0);
        assert_eq!(primary.window_minutes, Some(10_080));
        assert_eq!(primary.resets_at, date(Some("2026-11-20T00:00:00Z")));
        assert!(snapshot.secondary.is_none());
        assert!(snapshot.tertiary.is_none());
        assert_eq!(snapshot.scoped.len(), 1);
        assert_used(&snapshot.scoped[0].window, 75.0);
    }

    #[test]
    fn independent_bot_trials_and_expired_weekly_usage_do_not_replace_cursor_quota() {
        for patch in [
            json!({"isUnified": false}),
            json!({"isUnified": null}),
            json!({"includedLimitZero": true, "hasNonZeroIncludedLimit": true}),
            json!({"nextResetTimestampUtc": null}),
            json!({"nextResetTimestampUtc": "2026-11-14T00:00:00Z"}),
            json!({"usagePercent": -1}),
        ] {
            let mut value = json!({"isUnified": true, "includedLimitZero": false, "usagePercent": 100, "nextResetTimestampUtc": "2026-11-20T00:00:00Z"});
            value
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            let extra = Supplemental {
                weekly: Some(serde_json::from_value(value).unwrap()),
                ..Supplemental::default()
            };
            let snapshot = normalize(modern_summary(), &extra);
            assert_used(snapshot.primary.as_ref().unwrap(), 0.441_025_641_025_641);
            assert!(snapshot.secondary.is_some());
        }
        let old_allowance: WeeklyUsage = serde_json::from_value(json!({"isUnified": true, "hasNonZeroIncludedLimit": true, "usagePercent": 12, "nextResetTimestampUtc": "2026-11-20T00:00:00Z"})).unwrap();
        assert_used(&shared_weekly(&old_allowance, now()).unwrap(), 12.0);
    }

    #[test]
    fn unified_billing_uses_only_current_authoritative_spend_and_cap() {
        let mut value = modern_summary();
        value["membershipType"] = json!("unified_ultra");
        value["limitType"] = json!("user");
        let usage = json!({"availability": "available", "monthlyUsage": {"usedCents": 93, "limitCents": 1000, "creditsUsedCents": 500, "periodStart": "2026-11-01T00:00:00Z", "resetsAt": "2026-12-01T00:00:00Z"}});
        let extra = Supplemental {
            unified: Some(serde_json::from_value(usage.clone()).unwrap()),
            ..Supplemental::default()
        };
        let cost = normalize(value.clone(), &extra).provider_cost.unwrap();
        assert_near(cost.used, 0.93);
        assert_near(cost.limit, 10.0);
        assert_eq!(cost.period.as_deref(), Some("Monthly"));
        for patch in [
            json!({"periodStart": "2026-11-16T00:00:00Z"}),
            json!({"resetsAt": "2026-11-14T00:00:00Z"}),
            json!({"usedCents": -1}),
            json!({"limitCents": null}),
        ] {
            let mut invalid = usage.clone();
            invalid["monthlyUsage"]
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            let extra = Supplemental {
                unified: Some(serde_json::from_value(invalid).unwrap()),
                ..Supplemental::default()
            };
            assert_near(
                normalize(value.clone(), &extra).provider_cost.unwrap().used,
                1.25,
            );
        }
        value["limitType"] = json!("team");
        assert_near(normalize(value, &extra).provider_cost.unwrap().used, 1.25);
    }

    async fn mount_summary(server: &MockServer, body: Value) {
        Mock::given(method("GET"))
            .and(path("/api/usage-summary"))
            .and(header("cookie", "WorkosCursorSessionToken=selected-cookie"))
            .and(header("accept", "application/json"))
            .and(header(
                "user-agent",
                format!("caut/{}", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn pipeline_returns_required_summary_when_optional_endpoints_are_unavailable() {
        let server = MockServer::start().await;
        mount_summary(&server, modern_summary()).await;
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Cursor,
            SourceMode::Web,
            &context(&server),
        )
        .await;
        assert_eq!(outcome.source_label, "web");
        assert_eq!(outcome.attempts.len(), 1);
        assert_eq!(outcome.attempts[0].strategy_id, "cursor-web");
        let snapshot = outcome.result.unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 0.441_025_641_025_641);
        assert_near(snapshot.provider_cost.unwrap().used, 1.25);
        assert!(snapshot.identity.unwrap().account_email.is_none());
    }

    #[tokio::test]
    async fn optional_identity_and_legacy_requests_use_the_selected_cookie() {
        let server = MockServer::start().await;
        mount_summary(&server, modern_summary()).await;
        Mock::given(method("GET"))
            .and(path("/api/auth/me"))
            .and(header("cookie", "WorkosCursorSessionToken=selected-cookie"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"email": " chosen@example.com ", "sub": "user|selected+id"}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/dashboard/get-sand-usage-status"))
            .and(header("cookie", "WorkosCursorSessionToken=selected-cookie"))
            .and(header("origin", server.uri()))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/usage"))
            .and(query_param("user", "user|selected+id"))
            .and(header("cookie", "WorkosCursorSessionToken=selected-cookie"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"gpt-4": {"numRequests": 17, "maxRequestUsage": 100}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let snapshot = fetch("cursor-web", &context(&server)).await.unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 17.0);
        assert_eq!(
            snapshot.identity.unwrap().account_email.as_deref(),
            Some("chosen@example.com")
        );
    }

    #[tokio::test]
    async fn unified_billing_is_fetched_while_optional_identity_is_slow() {
        let server = MockServer::start().await;
        let mut value = modern_summary();
        value["membershipType"] = json!("unified_pro");
        value["limitType"] = json!("user");
        mount_summary(&server, value).await;
        Mock::given(method("GET"))
            .and(path("/api/auth/me"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"sub": "selected-user"}))
                    .set_delay(Duration::from_secs(1)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let observed_at = Utc::now();
        Mock::given(method("GET"))
            .and(path("/api/dashboard/v2/usage-status"))
            .and(query_param("scope", "user"))
            .and(header("cookie", "WorkosCursorSessionToken=selected-cookie"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "availability": "available",
                "monthlyUsage": {
                    "usedCents": 93, "limitCents": 1000,
                    "periodStart": (observed_at - chrono::Duration::days(1)).to_rfc3339(),
                    "resetsAt": (observed_at + chrono::Duration::days(1)).to_rfc3339()
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let deadline = Instant::now() + Duration::from_millis(300);
        let ctx = FetchContext {
            deadline: Some(deadline),
            ..context(&server)
        };
        let snapshot = tokio::time::timeout_at(deadline, fetch("cursor-web", &ctx))
            .await
            .expect("slow identity must not prevent independent billing enrichment")
            .unwrap();
        assert_near(snapshot.provider_cost.unwrap().used, 0.93);
        assert!(
            !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| request.url.path() == "/api/usage")
        );
    }

    #[tokio::test]
    async fn required_auth_and_service_errors_do_not_echo_bodies_or_follow_redirects() {
        for status in [302, 401, 403, 404, 500, 503] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/usage-summary"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", "https://untrusted.invalid/secret-marker")
                        .set_body_string("selected-cookie secret-marker"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch("cursor-web", &context(&server)).await.unwrap_err();
            assert!(!error.to_string().contains("selected-cookie"));
            assert!(!error.to_string().contains("secret-marker"));
            if matches!(status, 302 | 401 | 403) {
                assert!(matches!(error, CautError::AuthInvalid { .. }));
            } else {
                assert!(
                    matches!(error, CautError::ProviderApiError { status_code: Some(code), .. } if code == status)
                );
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(retry_after(" 75 ", now()), Some(Duration::from_secs(75)));
        assert_eq!(
            retry_after("Sun, 15 Nov 2026 12:02:00 GMT", now()),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            retry_after("Sun, 15 Nov 2026 11:59:00 GMT", now()),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after("not a delay", now()), None);
    }

    #[tokio::test]
    async fn required_rate_limit_retains_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/usage-summary"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "90")
                    .set_body_string("selected-cookie"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = fetch("cursor-web", &context(&server)).await.unwrap_err();
        assert!(!error.to_string().contains("selected-cookie"));
        assert!(
            matches!(error, CautError::RateLimited { retry_after: Some(delay), .. } if delay == Duration::from_secs(90))
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn malformed_required_json_is_a_safe_parse_error() {
        for body in [
            "<html>secret-marker</html>",
            r#"{"individualUsage":{"plan":{"used":"secret-marker"}}}"#,
            "{}",
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/usage-summary"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let error = fetch("cursor-web", &context(&server)).await.unwrap_err();
            assert!(matches!(error, CautError::ParseResponse(_)));
            assert!(!error.to_string().contains("secret-marker"));
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn slow_optional_requests_cannot_discard_required_usage_at_outer_deadline() {
        let server = MockServer::start().await;
        mount_summary(&server, modern_summary()).await;
        for endpoint in ["/api/auth/me", "/api/dashboard/get-sand-usage-status"] {
            Mock::given(path(endpoint))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({}))
                        .set_delay(Duration::from_secs(1)),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        let ctx = FetchContext {
            deadline: Some(deadline),
            ..context(&server)
        };
        let snapshot = tokio::time::timeout_at(deadline, fetch("cursor-web", &ctx))
            .await
            .expect("optional requests must finish before the overall deadline")
            .unwrap();
        assert_used(snapshot.primary.as_ref().unwrap(), 0.441_025_641_025_641);
        assert_near(snapshot.provider_cost.unwrap().used, 1.25);
    }

    #[tokio::test]
    async fn optional_work_is_skipped_when_only_completion_margin_remains() {
        let server = MockServer::start().await;
        let ctx = FetchContext {
            deadline: Some(Instant::now() + Duration::from_millis(10)),
            ..context(&server)
        };
        let client = CursorClient::new(&ctx).unwrap();
        let extra = supplemental(&client, &summary(modern_summary()), &ctx).await;
        assert!(extra.user.is_none());
        assert!(extra.weekly.is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expired_deadline_never_starts_the_required_request() {
        let server = MockServer::start().await;
        let ctx = FetchContext {
            deadline: Some(Instant::now()),
            ..context(&server)
        };
        let error = fetch("cursor-web", &ctx).await.unwrap_err();
        assert!(matches!(error, CautError::TimeoutWithProvider { .. }));
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
