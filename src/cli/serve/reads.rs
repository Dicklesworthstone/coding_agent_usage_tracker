//! REST reads of cached provider usage and observed service status.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use hyper::{Response, StatusCode};
use serde::Serialize;
use tokio::sync::RwLock;

use super::{ApiBody, ServerState, json_response};
use crate::core::models::{RobotOutput, StatusPayload, UsageCacheInfo};
use crate::core::provider::Provider;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

const MAX_QUERY_BYTES: usize = 4096;

type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_query(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn response(&self) -> Response<ApiBody> {
        json_response(self.status, &serde_json::json!({ "error": self.message }))
    }
}

/// Match complete route segments, not prefixes such as `/usage-extra`.
fn route(path: &str) -> Option<(&str, Option<&str>)> {
    let path = path.strip_prefix('/')?;
    let (kind, provider) = path
        .split_once('/')
        .map_or((path, None), |(kind, provider)| (kind, Some(provider)));
    matches!(kind, "usage" | "status").then_some((kind, provider))
}

pub(super) fn method_not_allowed(path: &str) -> Option<Response<ApiBody>> {
    let (_, provider) = route(path)?;
    if provider.is_some_and(|provider| Provider::from_cli_name(provider).is_err()) {
        return None;
    }
    let mut response = json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &serde_json::json!({ "error": "This endpoint accepts GET requests" }),
    );
    response.headers_mut().insert(
        hyper::header::ALLOW,
        hyper::header::HeaderValue::from_static("GET"),
    );
    Some(response)
}

pub(super) async fn response(
    path: &str,
    query: Option<&str>,
    state: Arc<RwLock<ServerState>>,
) -> Option<Response<ApiBody>> {
    let (kind, provider) = route(path)?;
    Some(match dispatch(kind, provider, query, state).await {
        Ok(response) => response,
        Err(error) => error.response(),
    })
}

async fn dispatch(
    kind: &str,
    provider: Option<&str>,
    query: Option<&str>,
    state: Arc<RwLock<ServerState>>,
) -> ApiResult<Response<ApiBody>> {
    let parameters = query_parameters(query, &["provider"])?;
    let provider = provider_filter(provider, &parameters)?;
    let state = state.read().await;
    if provider.is_some_and(|provider| !monitored(&state, provider)) {
        return Err(ApiError::not_found(
            "Provider is not monitored by this server",
        ));
    }
    Ok(if kind == "status" {
        status(&state, provider)
    } else {
        usage(&state, provider)
    })
}

fn provider_filter(
    path: Option<&str>,
    parameters: &BTreeMap<String, String>,
) -> ApiResult<Option<Provider>> {
    if path.is_some() && parameters.contains_key("provider") {
        return Err(ApiError::bad_query(
            "Select a provider in the path or query, not both",
        ));
    }
    if let Some(path) = path {
        return Provider::from_cli_name(path)
            .map(Some)
            .map_err(|_| ApiError::not_found("Unknown provider"));
    }
    parameters
        .get("provider")
        .map(|name| {
            Provider::from_cli_name(name)
                .map_err(|_| ApiError::bad_query("Unknown provider filter"))
        })
        .transpose()
}

fn monitored(state: &ServerState, provider: Provider) -> bool {
    state.providers.contains(&provider)
        || state
            .payloads
            .iter()
            .any(|payload| payload.provider == provider.cli_name())
        || state.provider_errors.contains_key(&provider)
        || state.account_errors.contains_key(&provider)
        || state
            .circuits
            .iter()
            .any(|circuit| circuit.provider == provider.cli_name())
}

fn errors(state: &ServerState, provider: Option<Provider>) -> Vec<String> {
    let Some(provider) = provider else {
        return state.errors.clone();
    };
    state
        .account_errors
        .get(&provider)
        .filter(|errors| !errors.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            state
                .provider_errors
                .get(&provider)
                .cloned()
                .into_iter()
                .collect()
        })
        .into_iter()
        .chain(state.refresh_error.iter().cloned())
        .collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedResponse<T> {
    #[serde(flatten)]
    output: RobotOutput<T>,
    from_cache: bool,
    last_refresh: Option<DateTime<Utc>>,
}

fn cached<T: Serialize>(state: &ServerState, mut output: RobotOutput<T>) -> Response<ApiBody> {
    output.meta.runtime = "daemon".into();
    json_response(
        StatusCode::OK,
        &CachedResponse {
            output,
            from_cache: true,
            last_refresh: state.last_refresh,
        },
    )
}

fn usage(state: &ServerState, provider: Option<Provider>) -> Response<ApiBody> {
    let now = Utc::now();
    let payloads = state
        .payloads
        .iter()
        .filter(|payload| provider.is_none_or(|provider| payload.provider == provider.cli_name()))
        .cloned()
        .map(|mut payload| {
            // Reading the daemon cache does not renew observation freshness.
            // Recalculate age even when its next background tick is far away.
            let observed = payload
                .cache
                .as_ref()
                .map_or(payload.usage.updated_at, |cache| cache.cached_at);
            let age = u64::try_from((now - observed).num_seconds().max(0)).unwrap_or(u64::MAX);
            let outdated = observed > now || age > DEFAULT_OFFLINE_TTL_SECS;
            if let Some(cache) = &mut payload.cache {
                cache.age_seconds = age;
                cache.stale = cache.stale || outdated;
            } else if outdated {
                payload.cache = Some(UsageCacheInfo {
                    cached_at: observed,
                    age_seconds: age,
                    stale: outdated,
                    reason: "offline".into(),
                    fetch_error: None,
                });
            }
            if payload.cache.is_some() {
                payload.forecasts = None;
            }
            payload
        })
        .collect();
    cached(state, RobotOutput::usage(payloads, errors(state, provider)))
}

#[derive(Serialize)]
struct StatusRow {
    provider: &'static str,
    status: Option<StatusPayload>,
}

fn status(state: &ServerState, filter: Option<Provider>) -> Response<ApiBody> {
    let rows: Vec<_> = Provider::ALL
        .iter()
        .copied()
        .filter(|provider| {
            filter.is_none_or(|wanted| *provider == wanted) && monitored(state, *provider)
        })
        .map(|provider| StatusRow {
            provider: provider.cli_name(),
            // A missing feed remains null; a usage fetch cannot prove service health.
            status: state
                .payloads
                .iter()
                .filter(|payload| payload.provider == provider.cli_name())
                .filter_map(|payload| payload.status.as_ref())
                .max_by_key(|status| status.updated_at)
                .cloned(),
        })
        .collect();
    cached(
        state,
        RobotOutput::with_errors("status", rows, errors(state, filter)),
    )
}

fn query_parameters(query: Option<&str>, allowed: &[&str]) -> ApiResult<BTreeMap<String, String>> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad_query("Query is too long"));
    }
    let mut values = BTreeMap::new();
    if query.is_empty() {
        return Ok(values);
    }
    for pair in query.split('&') {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| ApiError::bad_query("Expected query parameters as name=value"))?;
        let key = decode_query(key)?;
        let value = decode_query(value)?;
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_query(format!(
                "Unknown query parameter: {key}"
            )));
        }
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(ApiError::bad_query(format!("Invalid value for {key}")));
        }
        if values.insert(key.clone(), value).is_some() {
            return Err(ApiError::bad_query(format!(
                "Duplicate query parameter: {key}"
            )));
        }
    }
    Ok(values)
}

fn decode_query(value: &str) -> ApiResult<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        bytes.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = input.next().and_then(|byte| char::from(byte).to_digit(16));
                let low = input.next().and_then(|byte| char::from(byte).to_digit(16));
                let (Some(high), Some(low)) = (high, low) else {
                    return Err(ApiError::bad_query("Invalid percent encoding in query"));
                };
                u8::try_from(high * 16 + low).expect("two hexadecimal digits fit in a byte")
            }
            byte => byte,
        });
    }
    String::from_utf8(bytes).map_err(|_| ApiError::bad_query("Query must contain valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use http_body_util::BodyExt;
    use hyper::{Method, Request};
    use serde_json::{Value, json};
    use tokio::sync::Mutex;

    use crate::core::api_rate_limit::{ApiRateLimitConfig, ApiRateLimiter};
    use crate::core::models::StatusIndicator;
    use crate::test_utils::{make_test_provider_payload, make_test_status_payload};

    async fn request(state: &Arc<RwLock<ServerState>>, path: &str) -> (StatusCode, Value) {
        let response = super::super::handle_request(
            Request::builder()
                .uri(path)
                .header("Host", "localhost")
                .body(())
                .unwrap(),
            Arc::clone(state),
            std::time::Instant::now(),
            super::super::ApiAuth::default(),
            Arc::new(Mutex::new(
                ApiRateLimiter::new(&ApiRateLimitConfig::default()).unwrap(),
            )),
            "127.0.0.1".parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[hyper::header::CACHE_CONTROL], "no-store");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn cached_routes_preserve_accounts_timestamps_status_and_scoped_errors() {
        let schema: Value =
            serde_json::from_str(include_str!("../../../schemas/caut-v1.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        // The cache TTL is inclusive and ages use whole seconds. Place this
        // observation beyond the TTL instead of depending on a slow request
        // to advance an observation exactly at the boundary into staleness.
        let expired_age = DEFAULT_OFFLINE_TTL_SECS + 1;
        let observed = Utc::now() - Duration::seconds(i64::try_from(expired_age).unwrap());
        let mut a = make_test_provider_payload("codex", "oauth");
        a.account = Some("personal".into());
        a.usage.updated_at = observed;
        a.status = Some(make_test_status_payload(StatusIndicator::Major));
        let mut b = a.clone();
        b.account = Some("work".into());
        let mut claude = make_test_provider_payload("claude", "oauth");
        claude.status = None;
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex, Provider::Claude],
            payloads: vec![a, claude, b],
            account_errors: [(
                Provider::Codex,
                vec!["third Codex account unavailable".into()],
            )]
            .into(),
            provider_errors: [(Provider::Claude, "Claude unavailable".into())].into(),
            last_refresh: Some(observed),
            ..ServerState::default()
        }));
        for path in [
            "/usage/codex",
            "/api/v1/usage/codex",
            "/usage?provider=codex",
        ] {
            let (status, body) = request(&state, path).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["data"].as_array().unwrap().len(), 2);
            assert_eq!(body["data"][0]["account"], "personal");
            assert_eq!(body["data"][1]["account"], "work");
            assert_eq!(body["data"][0]["usage"]["updatedAt"], json!(observed));
            assert_eq!(body["data"][0]["cache"]["stale"], true);
            assert!(
                body["data"][0]["cache"]["ageSeconds"].as_u64().unwrap() > DEFAULT_OFFLINE_TTL_SECS
            );
            assert_eq!(body["errors"], json!(["third Codex account unavailable"]));
            assert_eq!(body["fromCache"], true);
            assert_eq!(body["lastRefresh"], json!(observed));
            assert!(validator.is_valid(&body), "{body}");
        }
        let (_, status) = request(&state, "/api/v1/status").await;
        assert_eq!(status["data"].as_array().unwrap().len(), 2);
        assert_eq!(status["data"][0]["status"]["indicator"], "major");
        assert!(status["data"][1]["status"].is_null());
        assert!(validator.is_valid(&status), "{status}");
        let (_, status) = request(&state, "/status/claude").await;
        assert_eq!(
            status["data"],
            json!([{ "provider": "claude", "status": null }])
        );
        // A request never changes the cache or republishes an observation.
        let state = state.read().await;
        assert!(state.payloads[0].cache.is_none());
        assert_eq!(state.refresh_count, 0);
    }

    #[tokio::test]
    async fn route_aliases_and_invalid_filters_have_consistent_http_results() {
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            ..ServerState::default()
        }));
        for path in [
            "/api/v1/usage",
            "/api/v1/status",
            "/api/v1/status/codex",
            "/api/v1/accounts",
            "/api/v1/budget",
            "/api/v1/health",
        ] {
            assert_eq!(request(&state, path).await.0, StatusCode::OK, "{path}");
        }
        for path in ["/usage/unknown", "/status/cursor", "/usage/codex/extra"] {
            assert_eq!(
                request(&state, path).await.0,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        for path in [
            "/usage?provider=codex&provider=claude",
            "/usage/codex?provider=codex",
            "/usage?provider=both",
            "/usage?refresh=true",
            "/status?provider=",
            "/usage?provider=%FF",
            "/usage?provider=%GG",
            "/usage?provider=%00",
            "/status?provider=codex&pr%6Fvider=claude",
        ] {
            assert_eq!(
                request(&state, path).await.0,
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
        let response = super::super::handle_request(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/usage/codex")
                .header("Host", "localhost")
                .body(())
                .unwrap(),
            state,
            std::time::Instant::now(),
            super::super::ApiAuth::default(),
            Arc::new(Mutex::new(
                ApiRateLimiter::new(&ApiRateLimitConfig::default()).unwrap(),
            )),
            "127.0.0.1".parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[hyper::header::ALLOW], "GET");
    }
}
