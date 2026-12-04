//! Measured Vertex AI project quotas from Google Cloud Monitoring.
//!
//! Uses existing authorized-user ADC or an explicitly selected OAuth token.
//! GAUGE allocation and rate-v2 measurements are paired with their exact project,
//! location, metric and limit. DELTA rate counters, Dynamic Shared Quota capacity,
//! and missing telemetry are never treated as a known percentage. gcloud retains
//! ownership of credential files.
//!
//! Contracts:
//! <https://cloud.google.com/monitoring/api/ref_v3/rest/v3/projects.timeSeries/list>
//! <https://cloud.google.com/monitoring/api/metrics_gcp_p_z#serviceruntime>
//! <https://cloud.google.com/docs/authentication/application-default-credentials>

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use futures::{StreamExt, stream::FuturesUnordered};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const MONITORING_BASE: &str = "https://monitoring.googleapis.com";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SERVICE: &str = "aiplatform.googleapis.com";
const ALLOCATION_USAGE: &str = "serviceruntime.googleapis.com/quota/allocation/usage";
const ALLOCATION_LIMIT: &str = "serviceruntime.googleapis.com/quota/limit";
const RATE_USAGE: &str = "serviceruntime.googleapis.com/quota/ratev2/net_usage";
const RATE_LIMIT: &str = "serviceruntime.googleapis.com/quota/ratev2/limit";
const TOKEN_ENV: &[&str] = &["VERTEXAI_ACCESS_TOKEN", "GOOGLE_CLOUD_ACCESS_TOKEN"];
const PROJECT_ENV: &[&str] = &[
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
];
const MAX_PAGES: usize = 32;
const REFRESH_MARGIN_SECONDS: i64 = 30;
const MAX_REFRESH_SLOTS: usize = 256;
const RATE_USAGE_MAX_AGE_MINUTES: i64 = 15;
// Allocation gauges repeat at least daily when unchanged, as do quota limits.
const SPARSE_GAUGE_MAX_AGE_HOURS: i64 = 25;

// Deliberately no Debug implementation: this type contains credentials.
#[derive(Default, Deserialize)]
struct Credentials {
    #[serde(rename = "type")]
    credential_type: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    project_id: Option<String>,
    quota_project_id: Option<String>,
    #[serde(alias = "account")]
    email: Option<String>,
    token_expiry: Option<DateTime<Utc>>,
    expiry_date: Option<i64>,
}

impl Credentials {
    fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(auth_error("the selected OAuth credential is empty"));
        }
        let mut credentials = if raw.starts_with('{') {
            serde_json::from_str::<Self>(raw)
                .map_err(|_| auth_error("invalid Google OAuth credential JSON"))?
        } else {
            Self {
                access_token: Some(common::strip_bearer(raw).to_string()),
                ..Self::default()
            }
        };
        if credentials
            .credential_type
            .as_deref()
            .is_some_and(|kind| kind != "authorized_user")
        {
            return Err(auth_error(
                "this ADC type is not supported directly; provide an OAuth access token from the intended credential using VERTEXAI_ACCESS_TOKEN",
            ));
        }
        for value in [
            &mut credentials.access_token,
            &mut credentials.refresh_token,
            &mut credentials.client_id,
            &mut credentials.client_secret,
            &mut credentials.project_id,
            &mut credentials.quota_project_id,
            &mut credentials.email,
        ] {
            *value = value.take().and_then(nonempty);
        }
        if credentials
            .access_token
            .as_deref()
            .is_some_and(|token| token.starts_with("AIza") || token.contains(char::is_whitespace))
        {
            return Err(auth_error(
                "Cloud Monitoring requires an OAuth access token, not a Google API key",
            ));
        }
        if credentials
            .expiry_date
            .is_some_and(|value| DateTime::from_timestamp_millis(value).is_none())
        {
            return Err(auth_error("invalid OAuth expiry timestamp"));
        }
        if credentials.access_token.is_none() && credentials.refresh_token.is_none() {
            return Err(auth_error(
                "Google credentials contain no access or refresh token",
            ));
        }
        Ok(credentials)
    }

    fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.token_expiry
            .or_else(|| self.expiry_date.and_then(DateTime::from_timestamp_millis))
    }
}

// Source material is retained only to create a non-secret cache fingerprint.
struct CredentialSource {
    credentials: Credentials,
    project: String,
    raw: String,
}

fn nonempty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == value.len() {
        Some(value)
    } else {
        Some(trimmed.to_string())
    }
}

fn auth_error(reason: &str) -> CautError {
    CautError::AuthInvalid {
        provider: Provider::VertexAI.cli_name().to_string(),
        reason: reason.to_string(),
    }
}

fn response_error(reason: &str) -> CautError {
    CautError::ParseResponse(format!("vertexai: {reason}"))
}

fn gcloud_directory() -> Option<PathBuf> {
    common::env_secret(&["CLOUDSDK_CONFIG"])
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                common::env_secret(&["APPDATA"]).map(|path| PathBuf::from(path).join("gcloud"))
            } else {
                common::home_dir().map(|home| home.join(".config/gcloud"))
            }
        })
}

fn credential_path() -> Option<PathBuf> {
    common::env_secret(&["GOOGLE_APPLICATION_CREDENTIALS"])
        .map(PathBuf::from)
        .or_else(|| gcloud_directory().map(|dir| dir.join("application_default_credentials.json")))
}

fn configured_project(directory: &Path) -> Option<String> {
    let name = common::env_secret(&["CLOUDSDK_ACTIVE_CONFIG_NAME"])
        .or_else(|| {
            fs::read_to_string(directory.join("active_config"))
                .ok()
                .and_then(nonempty)
        })
        .unwrap_or_else(|| "default".to_string());
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let content = fs::read_to_string(
        directory
            .join("configurations")
            .join(format!("config_{name}")),
    )
    .ok()?;
    project_from_config(&content)
}

fn project_from_config(content: &str) -> Option<String> {
    let mut core = false;
    for line in content.lines().map(str::trim) {
        if line.starts_with('[') {
            core = line == "[core]";
        } else if core
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "project"
        {
            return nonempty(value.to_string());
        }
    }
    None
}

fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 128
        && project
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && project
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':'))
}

fn credential_source(ctx: &FetchContext) -> Result<CredentialSource> {
    // A present but invalid selected credential must fail, never use ambient ADC.
    let explicit = ctx
        .account_token
        .clone()
        .or_else(|| TOKEN_ENV.iter().find_map(|name| std::env::var(name).ok()));
    let selected = explicit.is_some();
    let raw = if let Some(raw) = explicit {
        raw
    } else {
        let path = credential_path().ok_or_else(|| {
            auth_error("Google ADC was not found; run gcloud auth application-default login")
        })?;
        fs::read_to_string(path).map_err(|_| {
            auth_error("cannot read Google ADC; run gcloud auth application-default login")
        })?
    };
    let credentials = Credentials::parse(&raw)?;
    let environment_project = common::env_secret(PROJECT_ENV);
    let project = if selected {
        credentials
            .project_id
            .clone()
            .or_else(|| credentials.quota_project_id.clone())
            .or(environment_project)
    } else {
        environment_project
            .or_else(|| credentials.project_id.clone())
            .or_else(|| gcloud_directory().as_deref().and_then(configured_project))
            .or_else(|| credentials.quota_project_id.clone())
    }
    .ok_or_else(|| {
        CautError::Config(
            "Vertex AI needs a project: set GOOGLE_CLOUD_PROJECT or include project_id in the selected OAuth credential"
                .to_string(),
        )
    })?;
    if !valid_project(&project) {
        return Err(CautError::Config(
            "Invalid Vertex AI project identifier".to_string(),
        ));
    }
    Ok(CredentialSource {
        credentials,
        project,
        raw,
    })
}

fn monitoring_base(ctx: &FetchContext) -> Result<&str> {
    let base = ctx
        .api_base
        .as_deref()
        .unwrap_or(MONITORING_BASE)
        .trim_end_matches('/');
    let url = reqwest::Url::parse(base)
        .map_err(|_| CautError::Config("Invalid Vertex AI monitoring API base URL".to_string()))?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CautError::Config(
            "Invalid Vertex AI monitoring API base URL".to_string(),
        ));
    }
    Ok(base)
}

/// Non-secret cache scope includes the exact credential, project and endpoint.
#[must_use]
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let source = credential_source(ctx).ok()?;
    let material = serde_json::to_vec(&[
        source.raw.as_str(),
        source.project.as_str(),
        monitoring_base(ctx).ok()?,
    ])
    .ok()?;
    Some(hex::encode(Sha256::digest(material)))
}

/// Create the OAuth quota fetch plan.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::VertexAI,
        vec![FetchStrategy {
            id: "vertexai-oauth",
            kind: FetchKind::OAuth,
            is_available: |ctx| {
                ctx.account_token.is_some()
                    || TOKEN_ENV.iter().any(|name| std::env::var(name).is_ok())
                    || credential_path().is_some_and(|path| path.is_file())
            },
            should_fallback: |_| false,
        }],
    )
}

/// Fetch measured quotas for the selected Google Cloud project.
///
/// # Errors
/// Returns errors for unsupported credentials, OAuth/IAM failures, malformed or
/// incomplete responses, and missing recent measured quota data.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "vertexai-oauth" {
        return Err(super::unknown_strategy(Provider::VertexAI, strategy_id));
    }
    let source = credential_source(ctx)?;
    let base = monitoring_base(ctx)?;
    let client = common::http_client()?;
    OAuthSession {
        client: &client,
        source: &source,
        monitoring_base: base,
        token_url: TOKEN_URL,
    }
    .fetch()
    .await
}

async fn checked_json<T: DeserializeOwned>(request: RequestBuilder, oauth: bool) -> Result<T> {
    let response = request
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::VertexAI, &error))?;
    let status = response.status();
    if let Some(error) = common::rate_limit_error(Provider::VertexAI, &response) {
        return Err(error);
    }
    if !status.is_success() {
        if oauth && matches!(status.as_u16(), 400 | 401 | 403) {
            return Err(auth_error(
                "Google OAuth refresh was rejected; sign in again with the intended account",
            ));
        }
        if status.as_u16() == 401 {
            return Err(CautError::AuthExpired {
                provider: Provider::VertexAI.cli_name().to_string(),
            });
        }
        if status.as_u16() == 403 {
            return Err(auth_error(
                "Cloud Monitoring access denied; enable the API and grant monitoring.timeSeries.list on the selected project",
            ));
        }
        // Never include response bodies that might echo a supplied credential.
        return Err(common::status_error(Provider::VertexAI, status, ""));
    }
    response
        .json()
        .await
        .map_err(|_| response_error("response is not valid JSON for the expected API contract"))
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

struct CachedToken {
    access_token: String,
    obtained_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl CachedToken {
    fn is_fresh(&self, now: DateTime<Utc>) -> bool {
        now >= self.obtained_at && self.expires_at > now + Duration::seconds(REFRESH_MARGIN_SECONDS)
    }
}

#[derive(Default)]
struct TokenState {
    cached: Option<CachedToken>,
    original_rejected: bool,
}

impl TokenState {
    fn reject(&mut self, rejected: &str, original: Option<&str>) {
        self.original_rejected |= original == Some(rejected);
        if self
            .cached
            .as_ref()
            .is_some_and(|token| token.access_token == rejected)
        {
            self.cached = None;
        }
    }
}

type TokenSlot = Arc<Mutex<TokenState>>;
static REFRESH_CACHE: OnceLock<Mutex<HashMap<String, TokenSlot>>> = OnceLock::new();

/// Keep refreshes scoped to the exact selected credential, project and endpoints.
/// Tokens stay in memory; gcloud and the caller retain ownership of their files.
struct OAuthSession<'a> {
    client: &'a Client,
    source: &'a CredentialSource,
    monitoring_base: &'a str,
    token_url: &'a str,
}

impl OAuthSession<'_> {
    async fn slot(&self) -> TokenSlot {
        let mut digest = Sha256::new();
        for value in [
            self.source.raw.as_str(),
            self.source.project.as_str(),
            self.monitoring_base,
            self.token_url,
        ] {
            // Length prefixes keep arbitrary credential JSON unambiguous.
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
        let key = hex::encode(digest.finalize());
        let mut cache = REFRESH_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .await;
        if cache.len() >= MAX_REFRESH_SLOTS && !cache.contains_key(&key) {
            // Never evict a slot held by an in-flight fetch. Idle eviction only
            // causes a later renewal; it cannot change the chosen credential.
            cache.retain(|_, slot| Arc::strong_count(slot) > 1);
        }
        cache
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(TokenState::default())))
            .clone()
    }

    /// Return the token and whether this call exchanged the refresh credential.
    async fn access_token(
        &self,
        slot: &TokenSlot,
        rejected: Option<&str>,
    ) -> Result<(String, bool)> {
        let credentials = &self.source.credentials;
        let mut state = slot.lock().await;
        if let Some(rejected) = rejected {
            state.reject(rejected, credentials.access_token.as_deref());
        }
        let now = Utc::now();
        if let Some(token) = state.cached.as_ref().filter(|token| token.is_fresh(now)) {
            return Ok((token.access_token.clone(), false));
        }
        if rejected.is_none()
            && !state.original_rejected
            && let Some(token) = credentials.access_token.as_ref()
            && credentials.expires_at().is_none_or(|expiry| {
                expiry > now + Duration::seconds(REFRESH_MARGIN_SECONDS)
                    || credentials.refresh_token.is_none() && expiry > now
            })
        {
            return Ok((token.clone(), false));
        }
        state.cached = None;
        let token = refresh_access_token(self.client, credentials, self.token_url, now).await?;
        if rejected == Some(token.access_token.as_str())
            || state.original_rejected
                && credentials.access_token.as_deref() == Some(token.access_token.as_str())
        {
            return Err(auth_error(
                "Google OAuth returned the access token already rejected by Cloud Monitoring",
            ));
        }
        let access_token = token.access_token.clone();
        state.cached = Some(token);
        drop(state);
        Ok((access_token, true))
    }

    async fn fetch(&self) -> Result<UsageSnapshot> {
        let slot = self.slot().await;
        let (token, renewed) = self.access_token(&slot, None).await?;
        let result = self.fetch_quotas(&token).await;
        if !matches!(result, Err(CautError::AuthExpired { .. })) {
            return result;
        }
        // A freshly exchanged token has already used this fetch's one renewal.
        // Remember its rejection without starting another OAuth request.
        if renewed {
            slot.lock()
                .await
                .reject(&token, self.source.credentials.access_token.as_deref());
            return result;
        }
        // Only a Monitoring 401 can trigger one renewal and a fresh read of
        // every quota series. Permission failures and throttles never do.
        if self.source.credentials.refresh_token.is_none() {
            return result;
        }
        let (token, _) = self.access_token(&slot, Some(&token)).await?;
        let result = self.fetch_quotas(&token).await;
        if matches!(result, Err(CautError::AuthExpired { .. })) {
            slot.lock()
                .await
                .reject(&token, self.source.credentials.access_token.as_deref());
        }
        result
    }

    async fn fetch_quotas(&self, token: &str) -> Result<UsageSnapshot> {
        fetch_quotas(
            self.client,
            token,
            self.source,
            self.monitoring_base,
            Utc::now(),
        )
        .await
    }
}

async fn refresh_access_token(
    client: &Client,
    credentials: &Credentials,
    token_url: &str,
    now: DateTime<Utc>,
) -> Result<CachedToken> {
    let refresh_token = credentials.refresh_token.as_deref().ok_or_else(|| {
        auth_error("OAuth access token expired and no refresh token is available")
    })?;
    let client_id = credentials
        .client_id
        .as_deref()
        .ok_or_else(|| auth_error("ADC refresh requires its own client_id"))?;
    let client_secret = credentials
        .client_secret
        .as_deref()
        .ok_or_else(|| auth_error("ADC refresh requires its own client_secret"))?;
    // Use Url's form serializer without reqwest's optional form dependency.
    let mut encoded = reqwest::Url::parse(token_url)
        .map_err(|_| CautError::Config("Invalid Vertex AI OAuth token endpoint".to_string()))?;
    encoded.query_pairs_mut().clear().extend_pairs([
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
        ("client_secret", client_secret),
    ]);
    let body = encoded.query().unwrap_or_default().to_string();
    let response: TokenResponse = checked_json(
        client
            .post(token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body),
        true,
    )
    .await?;
    let token = nonempty(response.access_token)
        .filter(|token| !token.contains(char::is_whitespace))
        .ok_or_else(|| {
            auth_error("Google OAuth refresh returned an empty or invalid access token")
        })?;
    let expires_at = Duration::try_seconds(response.expires_in)
        .filter(|lifetime| *lifetime > Duration::zero())
        .and_then(|lifetime| now.checked_add_signed(lifetime))
        .filter(|expires| *expires > Utc::now())
        .ok_or_else(|| auth_error("Google OAuth refresh returned an invalid token lifetime"))?;
    Ok(CachedToken {
        access_token: token,
        obtained_at: now,
        expires_at,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimeSeriesResponse {
    #[serde(default)]
    time_series: Vec<TimeSeries>,
    next_page_token: Option<String>,
    #[serde(default)]
    execution_errors: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimeSeries {
    metric: LabeledType,
    resource: LabeledType,
    #[serde(default)]
    points: Vec<Point>,
    metric_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LabeledType {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct Point {
    interval: PointInterval,
    value: PointValue,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointInterval {
    end_time: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointValue {
    int64_value: Option<String>,
    double_value: Option<f64>,
}

impl PointValue {
    fn number(&self) -> Result<f64> {
        if self.double_value.is_some() && self.int64_value.is_some() {
            return Err(response_error(
                "quota measurement contains conflicting numeric fields",
            ));
        }
        let value = self.double_value.or_else(|| {
            self.int64_value
                .as_deref()
                .and_then(|value| value.parse::<f64>().ok())
        });
        value
            .filter(|value| value.is_finite())
            .ok_or_else(|| response_error("quota measurement is missing or non-finite"))
    }
}

fn monitoring_filter(project: &str, metric: &str) -> String {
    let project = if project.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("project={project}")
    } else {
        format!("project=\"{project}\"")
    };
    format!(
        "{project} AND resource.type=\"consumer_quota\" AND resource.labels.service=\"{SERVICE}\" AND metric.type=\"{metric}\""
    )
}

struct MonitoringQuery<'a> {
    client: &'a Client,
    token: &'a str,
    project: &'a str,
    base: &'a str,
    now: DateTime<Utc>,
}

impl MonitoringQuery<'_> {
    async fn fetch(&self, metric: &str, lookback: Duration) -> Result<Vec<TimeSeries>> {
        let mut url = reqwest::Url::parse(&format!(
            "{}/v3/projects/{}/timeSeries",
            self.base, self.project
        ))
        .map_err(|_| CautError::Config("Invalid Vertex AI monitoring endpoint".to_string()))?;
        let filter = monitoring_filter(self.project, metric);
        let from = (self.now - lookback).to_rfc3339();
        let until = self.now.to_rfc3339();
        url.query_pairs_mut().extend_pairs([
            ("filter", filter.as_str()),
            ("interval.startTime", from.as_str()),
            ("interval.endTime", until.as_str()),
            ("view", "FULL"),
            ("pageSize", "1000"),
        ]);
        let mut token = String::new();
        let mut seen = BTreeSet::new();
        let mut series = Vec::new();
        for _ in 0..MAX_PAGES {
            let mut page_url = url.clone();
            if !token.is_empty() {
                page_url.query_pairs_mut().append_pair("pageToken", &token);
            }
            let request = self.client.get(page_url).bearer_auth(self.token);
            let page: TimeSeriesResponse = checked_json(request, false).await?;
            if !page.execution_errors.is_empty() {
                return Err(response_error("Cloud Monitoring returned partial results"));
            }
            series.extend(page.time_series);
            let Some(next) = page.next_page_token.and_then(nonempty) else {
                return Ok(series);
            };
            if !seen.insert(next.clone()) {
                return Err(response_error("Cloud Monitoring repeated a page token"));
            }
            token = next;
        }
        Err(response_error(
            "Cloud Monitoring pagination exceeded the safety bound",
        ))
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct QuotaKey {
    project: String,
    location: String,
    metric: String,
    limit: String,
    window: String,
    dimensions: BTreeMap<String, String>,
}

impl QuotaKey {
    fn same_scope(&self, other: &Self) -> bool {
        self.project == other.project
            && self.location == other.location
            && self.metric == other.metric
            && self.window == other.window
            && self.dimensions == other.dimensions
    }

    fn label(&self) -> String {
        let metric = self
            .metric
            .strip_prefix("aiplatform.googleapis.com/")
            .unwrap_or(&self.metric);
        let mut label = if self.limit.is_empty() {
            format!("{metric} ({})", self.location)
        } else {
            format!("{metric} / {} ({})", self.limit, self.location)
        };
        if !self.window.is_empty() {
            let _ = write!(label, " [{}]", self.window);
        }
        for (name, value) in &self.dimensions {
            let _ = write!(label, " {name}={value}");
        }
        label
    }
}

#[derive(Clone, Copy)]
struct Measurement {
    value: f64,
    at: DateTime<Utc>,
}

struct Gauge {
    key: QuotaKey,
    method: String,
    window_start: Option<DateTime<Utc>>,
    measurement: Measurement,
}

fn parse_gauges(
    series: &[TimeSeries],
    expected_metric: &str,
    project: &str,
    now: DateTime<Utc>,
    lookback: Duration,
) -> Result<Vec<Gauge>> {
    let mut gauges = Vec::new();
    for entry in series {
        if entry.metric.kind != expected_metric
            || entry.resource.kind != "consumer_quota"
            || entry.resource.labels.get("service").map(String::as_str) != Some(SERVICE)
            || entry
                .metric_kind
                .as_deref()
                .is_some_and(|kind| kind != "GAUGE")
        {
            return Err(response_error("unexpected quota metric or resource type"));
        }
        let resource_project = entry
            .resource
            .labels
            .get("project_id")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| response_error("quota resource has no project identity"))?;
        if resource_project != project && !project.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(response_error(
                "quota response belongs to a different project",
            ));
        }
        let Some(point) = entry
            .points
            .iter()
            .filter(|point| {
                point.interval.end_time >= now - lookback && point.interval.end_time <= now
            })
            .max_by_key(|point| point.interval.end_time)
        else {
            continue;
        };
        let value = point.value.number()?;
        let labels = &entry.metric.labels;
        let metric = labels
            .get("quota_metric")
            .filter(|metric| metric.starts_with("aiplatform.googleapis.com/"))
            .ok_or_else(|| response_error("quota series has no Vertex AI quota metric"))?;
        let location = entry
            .resource
            .labels
            .get("location")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| response_error("quota series has no location"))?;
        let rate = matches!(expected_metric, RATE_USAGE | RATE_LIMIT);
        let dimensions = labels
            .iter()
            .filter(|(key, _)| {
                !(matches!(key.as_str(), "quota_metric" | "limit_name" | "window_size")
                    || rate && matches!(key.as_str(), "method" | "window_start_time"))
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        gauges.push(Gauge {
            key: QuotaKey {
                project: resource_project.clone(),
                location: location.clone(),
                metric: metric.clone(),
                limit: labels.get("limit_name").cloned().unwrap_or_default(),
                window: labels.get("window_size").cloned().unwrap_or_default(),
                dimensions,
            },
            method: if rate {
                labels.get("method").cloned().unwrap_or_default()
            } else {
                String::new()
            },
            window_start: labels
                .get("window_start_time")
                .and_then(|value| common::parse_timestamp_str(value)),
            measurement: Measurement {
                value,
                at: point.interval.end_time,
            },
        });
    }
    Ok(gauges)
}

fn window_duration(value: &str) -> Option<Duration> {
    let (number, multiplier) = if let Some(number) = value.strip_suffix('s') {
        (number, 1_i64)
    } else if let Some(number) = value.strip_suffix('m') {
        (number, 60)
    } else if let Some(number) = value.strip_suffix('h') {
        (number, 3600)
    } else {
        (value.strip_suffix('d')?, 86_400)
    };
    let seconds = number.parse::<i64>().ok()?.checked_mul(multiplier)?;
    (seconds > 0)
        .then(|| Duration::try_seconds(seconds))
        .flatten()
}

fn insert_measurement<K: Ord>(
    values: &mut BTreeMap<K, Measurement>,
    key: K,
    measurement: Measurement,
) -> Result<()> {
    if let Some(previous) = values.get(&key) {
        if previous.at > measurement.at {
            return Ok(());
        }
        if previous.at == measurement.at
            && (previous.value - measurement.value).abs() > f64::EPSILON
        {
            return Err(response_error(
                "conflicting quota measurements at the same timestamp",
            ));
        }
    }
    values.insert(key, measurement);
    Ok(())
}

type MethodMeasurements = BTreeMap<(String, Option<DateTime<Utc>>), Measurement>;

fn rate_window(
    key: &QuotaKey,
    measurements: &MethodMeasurements,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, Option<i32>, DateTime<Utc>)> {
    // Incomplete method metadata must not undercount a quota's consumption.
    if measurements.keys().any(|(_, start)| start.is_none()) {
        return None;
    }
    let start = measurements.keys().filter_map(|(_, start)| *start).max()?;
    if start > now {
        return None;
    }
    let duration = window_duration(&key.window)?;
    let reset = start
        .checked_add_signed(duration)
        .filter(|reset| *reset > now)?;
    let minutes = (duration.num_seconds() % 60 == 0)
        .then(|| i32::try_from(duration.num_minutes()).ok())
        .flatten();
    Some((reset, minutes, start))
}

fn quota_windows(
    usage: Vec<Gauge>,
    limits: Vec<Gauge>,
    rate: bool,
    now: DateTime<Utc>,
) -> Result<Vec<(ScopedWindow, DateTime<Utc>)>> {
    let mut limit_values = BTreeMap::new();
    for gauge in limits {
        // Keep a newer zero/unlimited value so an older positive cap cannot return.
        insert_measurement(&mut limit_values, gauge.key, gauge.measurement)?;
    }
    let mut usage_values: BTreeMap<QuotaKey, MethodMeasurements> = BTreeMap::new();
    for gauge in usage {
        if gauge.measurement.value < 0.0 {
            return Err(response_error("negative quota usage"));
        }
        insert_measurement(
            usage_values.entry(gauge.key).or_default(),
            (gauge.method, gauge.window_start),
            gauge.measurement,
        )?;
    }
    let mut windows = Vec::new();
    for (key, measurements) in usage_values {
        let candidates: Vec<_> = limit_values
            .iter()
            .filter(|(limit_key, limit)| {
                limit.value > 0.0
                    && key.same_scope(limit_key)
                    && (key.limit.is_empty() || key.limit == limit_key.limit)
            })
            .collect();
        if candidates.len() != 1 {
            continue;
        }
        let (limit_key, limit) = candidates[0];
        let (reset, minutes, current_start) = if rate {
            let Some((reset, minutes, start)) = rate_window(&key, &measurements, now) else {
                continue;
            };
            (Some(reset), minutes, Some(start))
        } else {
            (None, None, None)
        };
        let selected: Vec<_> = measurements
            .iter()
            .filter(|((_, start), _)| !rate || *start == current_start)
            .map(|(_, measurement)| *measurement)
            .collect();
        let used: f64 = selected.iter().map(|measurement| measurement.value).sum();
        if !used.is_finite() {
            return Err(response_error("quota usage total is non-finite"));
        }
        let Some(observed_at) = selected.iter().map(|measurement| measurement.at).min() else {
            continue;
        };
        windows.push((
            ScopedWindow {
                label: limit_key.label(),
                kind: Some(
                    if rate {
                        "vertexai_rate_v2"
                    } else {
                        "vertexai_allocation"
                    }
                    .to_string(),
                ),
                severity: None,
                is_active: true,
                window: RateWindow {
                    used_percent: (used / limit.value * 100.0).clamp(0.0, 100.0),
                    window_minutes: minutes,
                    resets_at: reset,
                    reset_description: None,
                },
            },
            observed_at,
        ));
    }
    Ok(windows)
}

fn make_snapshot(
    source: &CredentialSource,
    allocation_usage: &[TimeSeries],
    allocation_limits: &[TimeSeries],
    rate_usage: &[TimeSeries],
    rate_limits: &[TimeSeries],
    now: DateTime<Utc>,
) -> Result<UsageSnapshot> {
    let recent = Duration::minutes(RATE_USAGE_MAX_AGE_MINUTES);
    let daily = Duration::hours(SPARSE_GAUGE_MAX_AGE_HOURS);
    let allocation_usage = parse_gauges(
        allocation_usage,
        ALLOCATION_USAGE,
        &source.project,
        now,
        daily,
    )?;
    let allocation_limits = parse_gauges(
        allocation_limits,
        ALLOCATION_LIMIT,
        &source.project,
        now,
        daily,
    )?;
    let rate_usage = parse_gauges(rate_usage, RATE_USAGE, &source.project, now, recent)?;
    let rate_limits = parse_gauges(rate_limits, RATE_LIMIT, &source.project, now, daily)?;
    let projects: BTreeSet<_> = allocation_usage
        .iter()
        .chain(&allocation_limits)
        .chain(&rate_usage)
        .chain(&rate_limits)
        .map(|gauge| gauge.key.project.as_str())
        .collect();
    if projects.len() > 1 {
        return Err(response_error("quota response mixes multiple projects"));
    }
    let mut windows = quota_windows(allocation_usage, allocation_limits, false, now)?;
    windows.extend(quota_windows(rate_usage, rate_limits, true, now)?);
    let observed_at = windows.iter().map(|(_, at)| *at).min().ok_or_else(|| {
        common::fetch_failed(
            Provider::VertexAI,
            "No recent measurable Vertex AI quotas for this project. Missing, stale, ambiguous, expired or unlimited quotas are unavailable; Dynamic Shared Quota has no fixed utilization percentage.",
        )
    })?;
    windows.sort_by(|(left, _), (right, _)| {
        left.label
            .cmp(&right.label)
            .then_with(|| left.kind.cmp(&right.kind))
    });
    Ok(UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: None,
        secondary: None,
        tertiary: None,
        scoped: windows.into_iter().map(|(window, _)| window).collect(),
        balances: Vec::new(),
        provider_cost: None,
        // Do not renew a Monitoring measurement's age just because it was fetched again.
        updated_at: observed_at,
        identity: Some(ProviderIdentity {
            account_email: source.credentials.email.clone(),
            account_organization: Some(source.project.clone()),
            login_method: Some("Google Cloud Monitoring OAuth".to_string()),
        }),
    })
}

async fn fetch_quotas(
    client: &Client,
    token: &str,
    source: &CredentialSource,
    base: &str,
    now: DateTime<Utc>,
) -> Result<UsageSnapshot> {
    let query = MonitoringQuery {
        client,
        token,
        project: &source.project,
        base,
        now,
    };
    let recent = Duration::minutes(RATE_USAGE_MAX_AGE_MINUTES);
    let daily = Duration::hours(SPARSE_GAUGE_MAX_AGE_HOURS);
    let mut pending = FuturesUnordered::new();
    for (index, (metric, lookback)) in [
        (ALLOCATION_USAGE, daily),
        (ALLOCATION_LIMIT, daily),
        (RATE_USAGE, recent),
        (RATE_LIMIT, daily),
    ]
    .into_iter()
    .enumerate()
    {
        let query = &query;
        pending.push(async move { (index, query.fetch(metric, lookback).await) });
    }
    let mut series: [Vec<TimeSeries>; 4] = std::array::from_fn(|_| Vec::new());
    let mut failure = None;
    while let Some((index, result)) = pending.next().await {
        match result {
            // Preserve a received cooldown immediately, even when a sibling
            // query has returned a 401 or is still waiting for its body.
            Err(error @ CautError::RateLimited { .. }) => return Err(error),
            Err(error) => {
                // A 401 may be repaired only when no other failure rules out
                // a refresh. Do not treat IAM or server failures as token expiry.
                if failure
                    .as_ref()
                    .is_none_or(|previous| matches!(previous, CautError::AuthExpired { .. }))
                {
                    failure = Some(error);
                }
            }
            Ok(result) => series[index] = result,
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let [allocation_usage, allocation_limits, rate_usage, rate_limits] = series;
    make_snapshot(
        source,
        &allocation_usage,
        &allocation_limits,
        &rate_usage,
        &rate_limits,
        now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    fn source() -> CredentialSource {
        CredentialSource {
            credentials: Credentials::parse(
                r#"{"access_token":"selected-token","project_id":"project-a"}"#,
            )
            .unwrap(),
            project: "project-a".to_string(),
            raw: "fixture".to_string(),
        }
    }

    fn series(metric: &str, location: &str, limit: &str, value: f64, at: DateTime<Utc>) -> Value {
        json!({
            "metric": {"type": metric, "labels": {
                "quota_metric": "aiplatform.googleapis.com/test_quota",
                "limit_name": limit
            }},
            "resource": {"type": "consumer_quota", "labels": {
                "project_id": "project-a", "service": SERVICE, "location": location
            }},
            "metricKind": "GAUGE",
            "points": [{"interval": {"endTime": at}, "value": {"doubleValue": value}}]
        })
    }

    fn decode(values: Vec<Value>) -> Vec<TimeSeries> {
        serde_json::from_value(Value::Array(values)).unwrap()
    }

    #[test]
    fn credentials_require_the_selected_oauth_identity() {
        assert!(Credentials::parse("Bearer selected-token").is_ok());
        for invalid in [
            "",
            "Bearer ",
            "AIza-api-key",
            "not a token",
            "{}",
            r#"{"access_token":"AIza-api-key"}"#,
            r#"{"type":"service_account","private_key":"secret","client_email":"service@example.com"}"#,
        ] {
            assert!(Credentials::parse(invalid).is_err(), "{invalid}");
        }
        let selected = FetchContext::with_account("broken", "{}");
        assert!(credential_source(&selected).is_err());
        assert!(credential_fingerprint(&selected).is_none());
        assert!(credential_source(&FetchContext::with_account("empty", "")).is_err());
        assert_eq!(
            project_from_config("[other]\nproject = wrong\n[core]\nproject = correct\n"),
            Some("correct".to_string())
        );
        for invalid in ["../escape", "project\" OR true", ".", ""] {
            assert!(!valid_project(invalid));
        }
    }

    #[test]
    fn cache_fingerprints_isolate_projects_tokens_and_endpoints() {
        let context = |token: &str, project: &str| {
            FetchContext::with_account(
                "work",
                json!({"access_token": token, "project_id": project}).to_string(),
            )
        };
        let first = context("secret-a", "project-a");
        let fingerprint = credential_fingerprint(&first).unwrap();
        assert_eq!(fingerprint.len(), 64);
        assert!(!fingerprint.contains("secret-a"));
        assert_ne!(
            Some(fingerprint.clone()),
            credential_fingerprint(&context("secret-b", "project-a"))
        );
        assert_ne!(
            Some(fingerprint.clone()),
            credential_fingerprint(&context("secret-a", "project-b"))
        );
        let mut endpoint = first;
        endpoint.api_base = Some("https://monitoring.example.test".to_string());
        assert_ne!(Some(fingerprint), credential_fingerprint(&endpoint));
    }

    #[test]
    fn allocation_uses_latest_measurement_and_exact_location() {
        let now = Utc::now();
        let old = now - Duration::minutes(4);
        let mut western = series(ALLOCATION_USAGE, "us-west1", "", 20.0, old);
        western["points"].as_array_mut().unwrap().push(json!({
            "interval": {"endTime": now - Duration::minutes(10)},
            "value": {"int64Value": "90"}
        }));
        let usage = decode(vec![
            western,
            series(ALLOCATION_USAGE, "europe-west1", "", 40.0, now),
        ]);
        let limits = decode(vec![
            series(
                ALLOCATION_LIMIT,
                "us-west1",
                "capacity",
                100.0,
                now - Duration::hours(24),
            ),
            series(
                ALLOCATION_LIMIT,
                "europe-west1",
                "capacity",
                200.0,
                now - Duration::hours(24),
            ),
        ]);
        let snapshot = make_snapshot(&source(), &usage, &limits, &[], &[], now).unwrap();
        assert_eq!(snapshot.updated_at, old);
        assert_eq!(snapshot.scoped.len(), 2);
        assert!(snapshot.primary.is_none());
        assert!(
            snapshot
                .scoped
                .iter()
                .all(|window| (window.window.used_percent - 20.0).abs() < 0.001)
        );
        assert!(
            snapshot
                .scoped
                .iter()
                .all(|window| window.window.resets_at.is_none())
        );
        assert_eq!(
            snapshot.identity.unwrap().account_organization.as_deref(),
            Some("project-a")
        );
    }

    #[test]
    fn missing_ambiguous_uncapped_and_stale_data_are_not_zero_usage() {
        let now = Utc::now();
        let usage = decode(vec![series(ALLOCATION_USAGE, "global", "", 0.0, now)]);
        let cap = decode(vec![series(
            ALLOCATION_LIMIT,
            "global",
            "capacity",
            100.0,
            now,
        )]);
        let zero = make_snapshot(&source(), &usage, &cap, &[], &[], now).unwrap();
        assert!(zero.scoped[0].window.used_percent.abs() < f64::EPSILON);
        assert!(make_snapshot(&source(), &[], &cap, &[], &[], now).is_err());
        assert!(make_snapshot(&source(), &usage, &[], &[], &[], now).is_err());
        let ambiguous = decode(vec![
            series(ALLOCATION_LIMIT, "global", "first", 100.0, now),
            series(ALLOCATION_LIMIT, "global", "second", 1000.0, now),
        ]);
        assert!(make_snapshot(&source(), &usage, &ambiguous, &[], &[], now).is_err());
        let unlimited = decode(vec![series(
            ALLOCATION_LIMIT,
            "global",
            "capacity",
            -1.0,
            now,
        )]);
        assert!(make_snapshot(&source(), &usage, &unlimited, &[], &[], now).is_err());
        let stale = decode(vec![series(
            ALLOCATION_USAGE,
            "global",
            "",
            0.0,
            now - Duration::hours(26),
        )]);
        assert!(make_snapshot(&source(), &stale, &cap, &[], &[], now).is_err());
        let mut foreign = series(ALLOCATION_USAGE, "global", "", 0.0, now);
        foreign["resource"]["labels"]["project_id"] = json!("project-b");
        assert!(make_snapshot(&source(), &decode(vec![foreign]), &cap, &[], &[], now).is_err());
        let mut missing = series(ALLOCATION_USAGE, "global", "", 0.0, now);
        missing["points"][0]["value"] = json!({});
        assert!(make_snapshot(&source(), &decode(vec![missing]), &cap, &[], &[], now).is_err());
    }

    #[test]
    fn a_new_zero_or_unlimited_cap_never_revives_an_older_positive_cap() {
        let now = Utc::now();
        let usage = decode(vec![series(
            ALLOCATION_USAGE,
            "global",
            "capacity",
            40.0,
            now,
        )]);
        for current in [0.0, -1.0] {
            let limits = decode(vec![
                series(
                    ALLOCATION_LIMIT,
                    "global",
                    "capacity",
                    100.0,
                    now - Duration::hours(1),
                ),
                series(ALLOCATION_LIMIT, "global", "capacity", current, now),
            ]);
            assert!(make_snapshot(&source(), &usage, &limits, &[], &[], now).is_err());
        }
    }

    #[test]
    fn rate_windows_sum_methods_without_combining_previous_windows() {
        let now = Utc::now();
        let start = now - Duration::hours(1);
        let mut first = series(
            RATE_USAGE,
            "us-east1",
            "requests",
            20.0,
            now - Duration::minutes(2),
        );
        first["metric"]["labels"]["method"] = json!("generateContent");
        first["metric"]["labels"]["window_size"] = json!("2h");
        first["metric"]["labels"]["window_start_time"] = json!(start.timestamp().to_string());
        let mut second = first.clone();
        second["metric"]["labels"]["method"] = json!("streamGenerateContent");
        second["points"][0]["value"]["doubleValue"] = json!(30.0);
        let mut previous = first.clone();
        previous["metric"]["labels"]["window_start_time"] =
            json!((now - Duration::hours(3)).timestamp().to_string());
        previous["points"][0]["value"]["doubleValue"] = json!(190.0);
        let mut limit = series(
            RATE_LIMIT,
            "us-east1",
            "requests",
            200.0,
            now - Duration::hours(20),
        );
        limit["metric"]["labels"]["window_size"] = json!("2h");
        let limits = decode(vec![limit]);
        let snapshot = make_snapshot(
            &source(),
            &[],
            &[],
            &decode(vec![first.clone(), second.clone(), previous]),
            &limits,
            now,
        )
        .unwrap();
        let window = &snapshot.scoped[0];
        assert_eq!(window.kind.as_deref(), Some("vertexai_rate_v2"));
        assert!((window.window.used_percent - 25.0).abs() < 0.001);
        assert_eq!(window.window.window_minutes, Some(120));
        assert_eq!(
            window.window.resets_at.unwrap().timestamp(),
            (start + Duration::hours(2)).timestamp()
        );

        // Rate gauges have frequent samples; daily allocation freshness does not apply.
        let mut stale = first.clone();
        stale["points"][0]["interval"]["endTime"] = json!(now - Duration::minutes(16));
        assert!(make_snapshot(&source(), &[], &[], &decode(vec![stale]), &limits, now,).is_err());

        second["metric"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("window_start_time");
        assert!(
            make_snapshot(
                &source(),
                &[],
                &[],
                &decode(vec![first, second]),
                &limits,
                now,
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn monitoring_and_oauth_refresh_preserve_server_cooldowns() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "1800")
                    .set_body_string("private-provider-diagnostic"),
            )
            .expect(2)
            .mount(&server)
            .await;
        for oauth in [false, true] {
            let error =
                checked_json::<Value>(common::http_client().unwrap().get(server.uri()), oauth)
                    .await
                    .unwrap_err();
            assert_eq!(
                error.retry_after(),
                Some(std::time::Duration::from_secs(1800))
            );
            assert!(matches!(&error, CautError::RateLimited { .. }));
            assert!(!error.to_string().contains("private-provider-diagnostic"));
        }
    }

    #[tokio::test]
    async fn selected_token_fetches_paginated_project_scoped_quotas() {
        let server = MockServer::start().await;
        // Unchanged allocation gauges are repeated daily; preserve their observed age.
        let at = Utc::now() - Duration::hours(23);
        let usage = series(ALLOCATION_USAGE, "global", "", 45.0, at);
        Mock::given(method("GET"))
            .and(path("/v3/projects/project-a/timeSeries"))
            .and(header("authorization", "Bearer selected-token"))
            .and(query_param(
                "filter",
                monitoring_filter("project-a", ALLOCATION_USAGE),
            ))
            .respond_with(move |request: &wiremock::Request| {
                let parameters: BTreeMap<_, _> = request.url.query_pairs().collect();
                let from = DateTime::parse_from_rfc3339(&parameters["interval.startTime"]).unwrap();
                let until = DateTime::parse_from_rfc3339(&parameters["interval.endTime"]).unwrap();
                assert_eq!(until - from, Duration::hours(25));
                if request
                    .url
                    .query_pairs()
                    .any(|(key, value)| key == "pageToken" && value == "second+&=page")
                {
                    ResponseTemplate::new(200).set_body_json(json!({"timeSeries": [usage.clone()]}))
                } else {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"nextPageToken": "second+&=page"}))
                }
            })
            .expect(2)
            .mount(&server)
            .await;
        for metric in [ALLOCATION_LIMIT, RATE_USAGE, RATE_LIMIT] {
            let body = if metric == ALLOCATION_LIMIT {
                json!({"timeSeries": [series(metric, "global", "capacity", 100.0, at)]})
            } else {
                json!({})
            };
            Mock::given(method("GET"))
                .and(path("/v3/projects/project-a/timeSeries"))
                .and(header("authorization", "Bearer selected-token"))
                .and(query_param(
                    "filter",
                    monitoring_filter("project-a", metric),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }
        let mut context = FetchContext::with_account(
            "selected",
            r#"{"access_token":"selected-token","project_id":"project-a"}"#,
        );
        context.api_base = Some(server.uri());
        let snapshot = fetch("vertexai-oauth", &context).await.unwrap();
        assert_eq!(snapshot.updated_at, at);
        assert_eq!(snapshot.scoped.len(), 1);
        assert!((snapshot.scoped[0].window.used_percent - 45.0).abs() < 0.001);
        assert_eq!(
            snapshot.identity.unwrap().account_organization.as_deref(),
            Some("project-a")
        );
    }

    #[tokio::test]
    async fn pagination_rejects_repeated_cursors_and_partial_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"nextPageToken": "again"})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = common::http_client().unwrap();
        let base = server.uri();
        let query = MonitoringQuery {
            client: &client,
            token: "selected",
            project: "project-a",
            base: &base,
            now: Utc::now(),
        };
        let error = query
            .fetch(ALLOCATION_USAGE, Duration::minutes(15))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("repeated a page token"));
        let partial = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "executionErrors": [{"code": 13, "message": "partial"}]
            })))
            .expect(1)
            .mount(&partial)
            .await;
        let base = partial.uri();
        let query = MonitoringQuery {
            base: &base,
            ..query
        };
        assert!(
            query
                .fetch(ALLOCATION_USAGE, Duration::minutes(15))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn adc_refresh_uses_its_own_client_and_rejects_malformed_success() {
        let server = MockServer::start().await;
        let credentials = Credentials::parse(
            r#"{
            "type":"authorized_user", "refresh_token":"my+refresh&token",
            "client_id":"my-client", "client_secret":"my+secret&value"
        }"#,
        )
        .unwrap();
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .respond_with(|request: &wiremock::Request| {
                let form = std::str::from_utf8(&request.body).unwrap();
                assert!(form.contains("client_id=my-client"));
                assert!(form.contains("client_secret=my%2Bsecret%26value"));
                assert!(form.contains("refresh_token=my%2Brefresh%26token"));
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "refreshed-token", "expires_in": 3600
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
        let token = refresh_access_token(
            &common::http_client().unwrap(),
            &credentials,
            &format!("{}/token", server.uri()),
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(token.access_token, "refreshed-token");
        assert_eq!(token.expires_at - token.obtained_at, Duration::hours(1));
        Mock::given(method("POST"))
            .and(path("/invalid"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token":" ", "expires_in":3600
            })))
            .mount(&server)
            .await;
        assert!(
            refresh_access_token(
                &common::http_client().unwrap(),
                &credentials,
                &format!("{}/invalid", server.uri()),
                Utc::now(),
            )
            .await
            .is_err()
        );
    }

    fn refresh_source(access: Option<&str>, refresh: &str) -> CredentialSource {
        let raw = json!({
            "type": "authorized_user", "access_token": access,
            "refresh_token": refresh, "client_id": "fixture-client",
            "client_secret": "fixture-secret", "project_id": "project-a"
        })
        .to_string();
        CredentialSource {
            credentials: Credentials::parse(&raw).unwrap(),
            project: "project-a".to_string(),
            raw,
        }
    }

    async fn healthy_quota(server: &MockServer, token: &str, observed: DateTime<Utc>) {
        for metric in [ALLOCATION_USAGE, ALLOCATION_LIMIT, RATE_USAGE, RATE_LIMIT] {
            let body = match metric {
                ALLOCATION_USAGE => {
                    json!({"timeSeries": [series(metric, "global", "capacity", 45.0, observed)]})
                }
                ALLOCATION_LIMIT => {
                    json!({"timeSeries": [series(metric, "global", "capacity", 100.0, observed)]})
                }
                _ => json!({}),
            };
            Mock::given(method("GET"))
                .and(header("authorization", format!("Bearer {token}")))
                .and(query_param(
                    "filter",
                    monitoring_filter("project-a", metric),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    async fn concurrent_and_repeated_adc_reads_share_one_refresh() {
        let server = MockServer::start().await;
        let source = refresh_source(None, "refresh-concurrent");
        let raw = source.raw.clone();
        let client = common::http_client().unwrap();
        let base = server.uri();
        let token_url = format!("{base}/token");
        let session = OAuthSession {
            client: &client,
            source: &source,
            monitoring_base: &base,
            token_url: &token_url,
        };
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "renewed", "expires_in": 3600}))
                    .set_delay(std::time::Duration::from_millis(50)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let observed = Utc::now() - Duration::minutes(2);
        healthy_quota(&server, "renewed", observed).await;
        let (first, second) = tokio::join!(session.fetch(), session.fetch());
        for snapshot in [
            first.unwrap(),
            second.unwrap(),
            session.fetch().await.unwrap(),
        ] {
            assert_eq!(snapshot.updated_at, observed);
            assert_eq!(snapshot.scoped.len(), 1);
            assert!((snapshot.scoped[0].window.used_percent - 45.0).abs() < 0.001);
        }
        assert_eq!(source.raw, raw);
        assert!(source.credentials.access_token.is_none());
        assert_eq!(server.received_requests().await.unwrap().len(), 13);
    }

    #[tokio::test]
    async fn rejected_original_is_replaced_once_and_not_reused_on_the_next_poll() {
        let server = MockServer::start().await;
        let source = refresh_source(Some("revoked-original"), "refresh-revoked");
        let client = common::http_client().unwrap();
        let base = server.uri();
        let token_url = format!("{base}/token");
        let session = OAuthSession {
            client: &client,
            source: &source,
            monitoring_base: &base,
            token_url: &token_url,
        };
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer revoked-original"))
            .respond_with(ResponseTemplate::new(401))
            .expect(4)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "replacement", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        healthy_quota(&server, "replacement", Utc::now() - Duration::minutes(1)).await;
        assert_eq!(session.fetch().await.unwrap().scoped.len(), 1);
        assert_eq!(session.fetch().await.unwrap().scoped.len(), 1);
        assert_eq!(server.received_requests().await.unwrap().len(), 13);
    }

    #[tokio::test]
    async fn refresh_cache_isolated_by_credential_project_and_both_endpoints() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        let source = refresh_source(None, "refresh-first");
        let other_source = refresh_source(None, "refresh-second");
        let mut other_project = refresh_source(None, "refresh-first");
        other_project.project = "project-b".to_string();
        let client = common::http_client().unwrap();
        let base = server.uri();
        let other_base = format!("{base}/other-monitor");
        let token_url = format!("{base}/token");
        let other_token_url = format!("{base}/other-token");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let sequence = counted.fetch_add(1, Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": format!("issued-{sequence}"), "expires_in": 3600
                }))
            })
            .expect(5)
            .mount(&server)
            .await;
        let first = OAuthSession {
            client: &client,
            source: &source,
            monitoring_base: &base,
            token_url: &token_url,
        };
        let slot = first.slot().await;
        assert_eq!(first.access_token(&slot, None).await.unwrap().0, "issued-1");
        for (index, session) in [
            OAuthSession {
                source: &other_source,
                ..first
            },
            OAuthSession {
                source: &other_project,
                ..first
            },
            OAuthSession {
                monitoring_base: &other_base,
                ..first
            },
            OAuthSession {
                token_url: &other_token_url,
                ..first
            },
        ]
        .iter()
        .enumerate()
        {
            let slot = session.slot().await;
            assert_eq!(
                session.access_token(&slot, None).await.unwrap().0,
                format!("issued-{}", index + 2)
            );
        }
        assert_eq!(first.access_token(&slot, None).await.unwrap().0, "issued-1");
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn expired_cache_renews_and_late_rejection_keeps_the_new_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        let source = refresh_source(None, "refresh-expiry");
        let client = common::http_client().unwrap();
        let base = server.uri();
        let token_url = format!("{base}/token");
        let session = OAuthSession {
            client: &client,
            source: &source,
            monitoring_base: &base,
            token_url: &token_url,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let sequence = counted.fetch_add(1, Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": format!("issued-{sequence}"), "expires_in": 3600
                }))
            })
            .expect(2)
            .mount(&server)
            .await;
        let slot = session.slot().await;
        assert_eq!(
            session.access_token(&slot, None).await.unwrap().0,
            "issued-1"
        );
        slot.lock().await.cached.as_mut().unwrap().expires_at =
            Utc::now() + Duration::seconds(REFRESH_MARGIN_SECONDS);
        assert_eq!(
            session.access_token(&slot, None).await.unwrap().0,
            "issued-2"
        );
        assert_eq!(
            session.access_token(&slot, Some("issued-1")).await.unwrap(),
            ("issued-2".to_string(), false)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_rejected_new_token_is_evicted_without_a_second_refresh() {
        for original in [None, Some("original")] {
            let server = MockServer::start().await;
            let source = refresh_source(original, "refresh-rejected");
            let client = common::http_client().unwrap();
            let base = server.uri();
            let token_url = format!("{base}/token");
            let session = OAuthSession {
                client: &client,
                source: &source,
                monitoring_base: &base,
                token_url: &token_url,
            };
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(401))
                .expect(if original.is_some() { 8 } else { 4 })
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "also-rejected", "expires_in": 3600
                })))
                .expect(1)
                .mount(&server)
                .await;
            let error = session.fetch().await.unwrap_err();
            assert!(matches!(error, CautError::AuthExpired { .. }));
            let slot = session.slot().await;
            assert!(slot.lock().await.cached.is_none());
        }
    }

    #[tokio::test]
    async fn permission_server_and_malformed_responses_never_trigger_refresh() {
        for status in [403, 500, 200] {
            let server = MockServer::start().await;
            let source = refresh_source(Some("original"), "refresh-no-retry");
            let client = common::http_client().unwrap();
            let base = server.uri();
            let token_url = format!("{base}/token");
            let session = OAuthSession {
                client: &client,
                source: &source,
                monitoring_base: &base,
                token_url: &token_url,
            };
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_string("private-invalid-body"))
                .expect(4)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&server)
                .await;
            let error = session.fetch().await.unwrap_err();
            assert!(!matches!(error, CautError::AuthExpired { .. }));
            assert!(!error.to_string().contains("private-invalid-body"));
        }
    }

    #[tokio::test]
    async fn a_sibling_cooldown_prevents_refresh_even_after_a_401() {
        let server = MockServer::start().await;
        let source = refresh_source(Some("original"), "refresh-cooldown");
        let client = common::http_client().unwrap();
        let base = server.uri();
        let token_url = format!("{base}/token");
        let session = OAuthSession {
            client: &client,
            source: &source,
            monitoring_base: &base,
            token_url: &token_url,
        };
        Mock::given(method("GET"))
            .and(query_param(
                "filter",
                monitoring_filter("project-a", ALLOCATION_USAGE),
            ))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        for metric in [ALLOCATION_LIMIT, RATE_USAGE, RATE_LIMIT] {
            Mock::given(method("GET"))
                .and(query_param(
                    "filter",
                    monitoring_filter("project-a", metric),
                ))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("Retry-After", "1800")
                        .set_delay(std::time::Duration::from_millis(50)),
                )
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let error = session.fetch().await.unwrap_err();
        assert!(matches!(error, CautError::RateLimited { .. }));
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(1800))
        );
    }

    #[tokio::test]
    async fn refresh_lifetimes_must_be_positive_and_representable() {
        let server = MockServer::start().await;
        let source = refresh_source(None, "refresh-lifetime");
        let client = common::http_client().unwrap();
        for expires_in in [0_i64, -1, i64::MAX] {
            let endpoint = format!("/token-{expires_in}");
            Mock::given(method("POST"))
                .and(path(&endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "new-token", "expires_in": expires_in
                })))
                .expect(1)
                .mount(&server)
                .await;
            assert!(
                refresh_access_token(
                    &client,
                    &source.credentials,
                    &format!("{}{endpoint}", server.uri()),
                    Utc::now(),
                )
                .await
                .is_err()
            );
        }
        let now = Utc::now();
        let token = CachedToken {
            access_token: "example".to_string(),
            obtained_at: now,
            expires_at: now + Duration::hours(1),
        };
        assert!(token.is_fresh(now));
        assert!(!token.is_fresh(now - Duration::seconds(1)));
        assert!(!token.is_fresh(now + Duration::hours(1)));
    }
}
