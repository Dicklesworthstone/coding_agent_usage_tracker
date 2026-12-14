//! Background HTTP server for programmatic queries.
//!
//! The server monitors installed provider logins, captures account-aware
//! history on both a timer and credential changes, and exposes cached data.

mod alerts;
mod collection;
mod events;
pub(super) mod history;
mod reads;
mod refresh;
mod reports;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures::future::{AbortHandle, Abortable, Aborted, BoxFuture};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, HOST, RETRY_AFTER, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock};
use tokio::time::{Duration, interval};

use crate::cli::args::ServeArgs;
use crate::cli::daemon::Registration;
use crate::cli::polling::{mark_cached, same_account};
use crate::cli::rotation::automatic::{self, AutomaticOutcome};
use crate::cli::usage::{
    MonitoredScopes, MonitoredSelection, PendingUsageReport, UsageFetchReport,
    fetch_monitored_usage, monitored_account_revisions, monitored_selection,
    resolve_usage_providers,
};
use crate::cli::watch::{BudgetMonitor, MonitoredBudget};
use crate::core::api_rate_limit::{ApiRateLimiter, RateLimitExceeded};
use crate::core::circuit_breaker::{CircuitBreaker, CircuitHealth};
use crate::core::credential_watcher::{CredentialWatcher, SavedAccountWatcher, WatchEvent};
use crate::core::models::ProviderPayload;
use crate::core::provider::Provider;
use crate::core::quota_alerts::{AlertOrigin, QuotaAlertMonitor, QuotaAlertPermit, QuotaAlerts};
use crate::error::{CautError, Result};
use crate::storage::history::AccountUsageSummary;
use crate::storage::multi_account::SnapshotTrigger;
use crate::storage::{AppPaths, HistoryStore};

/// A configured secret is never kept in discovery files, logs or debug output.
/// Authentication state retains only its digest after reading the configuration.
#[derive(Clone, Copy, Default)]
struct ApiAuth {
    token_digest: Option<[u8; 32]>,
}

impl ApiAuth {
    fn for_bind(ip: IpAddr, token: Option<&str>) -> Result<Self> {
        if token.is_none() && !ip.is_loopback() {
            return Err(CautError::Config(
                "Non-loopback HTTP listeners require authentication. Set CAUT_API_TOKEN or use --api-token-file."
                    .into(),
            ));
        }
        Ok(Self {
            token_digest: token.map(|token| Sha256::digest(token.as_bytes()).into()),
        })
    }

    fn allows(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token_digest else {
            return true;
        };
        let mut values = headers.get_all(AUTHORIZATION).iter();
        let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
            return false;
        };
        // Multiple credentials are ambiguous; never let proxies and the server
        // disagree on which Authorization field authenticates a request.
        if values.next().is_some() {
            return false;
        }
        let Some((scheme, token)) = value.split_once(' ') else {
            return false;
        };
        let token = token.trim_start_matches(' ');
        if !scheme.eq_ignore_ascii_case("Bearer") || !valid_api_token(token) {
            return false;
        }
        let actual: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        bool::from(expected.ct_eq(&actual))
    }
}

/// Resolve the same secret for the server and CLI client. An explicitly selected
/// file wins over the environment, including when it is missing or invalid.
/// Tokens must use the bearer-token character set and fit in an HTTP header.
pub(super) fn load_api_token(path: Option<&Path>) -> Result<Option<String>> {
    let value = if let Some(path) = path {
        Some(std::fs::read_to_string(path).map_err(|error| {
            CautError::Config(format!(
                "Cannot read API token file {}: {error}",
                path.display()
            ))
        })?)
    } else {
        match std::env::var("CAUT_API_TOKEN") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(CautError::Config(
                    "CAUT_API_TOKEN must contain a valid bearer token".into(),
                ));
            }
        }
    };
    value
        .map(|value| {
            let token = value.trim();
            if !valid_api_token(token) {
                return Err(CautError::Config(
                    "The API token must contain 1 to 4096 bearer-token characters (letters, digits, - . _ ~ + / =), with no embedded whitespace."
                        .into(),
                ));
            }
            Ok(token.to_string())
        })
        .transpose()
}

fn valid_api_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 4096
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
        })
}

/// Unauthenticated local access must not be reachable through an arbitrary DNS
/// name: a browser could rebind that name to loopback and read private usage.
fn has_local_host(headers: &HeaderMap) -> bool {
    let mut hosts = headers.get_all(HOST).iter();
    let Some(host) = hosts.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if hosts.next().is_some() || host.contains('@') {
        return false;
    }
    let Ok(uri) = format!("http://{host}").parse::<hyper::Uri>() else {
        return false;
    };
    if uri
        .authority()
        .is_none_or(|authority| authority.as_str() != host)
    {
        return false;
    }
    uri.host().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case("localhost.")
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

/// Latest budget evaluation, published independently of provider polling.
/// Cached observations shared between refreshes and HTTP handlers.
#[derive(Debug, Clone, Default)]
struct ServerState {
    providers: Vec<Provider>,
    local_reports: Arc<reports::LocalReports>,
    local_collection: Arc<collection::LocalCollection>,
    refresh_requests: Option<tokio::sync::mpsc::Sender<refresh::RefreshRequest>>,
    events: events::UsageEvents,
    budget: Arc<MonitoredBudget>,
    payloads: Vec<ProviderPayload>,
    errors: Vec<String>,
    last_refresh: Option<chrono::DateTime<chrono::Utc>>,
    refresh_count: u64,
    accounts: Vec<AccountUsageSummary>,
    credential_watches: usize,
    last_credential_change: Option<chrono::DateTime<chrono::Utc>>,
    circuits: Vec<CircuitHealth>,
    provider_errors: HashMap<Provider, String>,
    account_errors: HashMap<Provider, Vec<String>>,
    automatic_outcomes: HashMap<Provider, AutomaticOutcome>,
    account_revisions: HashMap<Provider, [u8; 32]>,
    selection_scopes: MonitoredScopes,
    refresh_error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    uptime_seconds: u64,
    last_refresh: Option<chrono::DateTime<chrono::Utc>>,
    refresh_count: u64,
    cached_providers: usize,
    cached_errors: usize,
    credential_watches: usize,
    auto_switch: Vec<AutomaticOutcome>,
    local_collection: collection::Health,
    last_credential_change: Option<chrono::DateTime<chrono::Utc>>,
    circuits: Vec<CircuitHealth>,
}

type ApiBody = UnsyncBoxBody<Bytes, std::convert::Infallible>;

async fn handle_request<B: Send>(
    req: Request<B>,
    state: Arc<RwLock<ServerState>>,
    started_at: std::time::Instant,
    auth: ApiAuth,
    limits: Arc<Mutex<ApiRateLimiter>>,
    peer: IpAddr,
) -> std::result::Result<Response<ApiBody>, std::convert::Infallible> {
    // Use the transport peer only. Forwarded headers and reconnecting with a
    // different source port must not reset a client's request budget.
    let rate_limit = {
        let mut limiter = limits.lock().await;
        limiter.check(peer, Instant::now())
    };
    if let Err(limited) = rate_limit {
        return Ok(rate_limited_response(limited));
    }
    // Authenticate before route selection or data access so every endpoint,
    // including health checks and future routes, shares the same boundary.
    if !auth.allows(req.headers()) {
        let mut response = json_response(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({ "error": "Authentication required" }),
        );
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            hyper::header::HeaderValue::from_static("Bearer realm=\"caut\""),
        );
        return Ok(response);
    }
    if auth.token_digest.is_none() && !has_local_host(req.headers()) {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            &serde_json::json!({ "error": "Unauthenticated requests must use localhost or a loopback IP address" }),
        ));
    }
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    tracing::debug!(%method, %path, "Handling request");

    if method == Method::POST
        && auth.token_digest.is_none()
        && !refresh::allows_browser_mutation(req.headers())
    {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            &serde_json::json!({ "error": "Browser refresh requests must come from the same origin" }),
        ));
    }
    let route = path
        .strip_prefix("/api/v1/")
        .map_or_else(|| path.clone(), |suffix| format!("/{suffix}"));
    if let Some(response) = refresh::response(&method, &route, req.uri().query(), &state).await {
        return Ok(response);
    }
    if method == Method::GET
        && let Some(history_route) = history::route(&route)
    {
        return Ok(history::response(history_route, req.uri().query()).await);
    }
    if method == Method::GET
        && let Some(response) = reads::response(&route, req.uri().query(), Arc::clone(&state)).await
    {
        return Ok(response);
    }
    if method != Method::GET
        && let Some(response) = reads::method_not_allowed(&route)
    {
        return Ok(response);
    }

    let response = match (method, route.as_str()) {
        (Method::GET, "/accounts") => accounts_response(&state).await,
        (Method::GET, "/events" | "/api/v1/events") => {
            events::response(state, req.uri().query()).await
        }
        (Method::GET, "/budget") => {
            let budget = Arc::clone(&state.read().await.budget);
            json_response(StatusCode::OK, budget.as_ref())
        }
        (Method::GET, "/cost") => reports::response(reports::Kind::Cost, state).await,
        (Method::GET, "/session") => reports::response(reports::Kind::Session, state).await,
        (Method::GET, "/report") => reports::periodic_response(req.uri().query(), state).await,
        (Method::GET, "/alerts") => alerts::response(req.uri().query()).await,
        (_, "/report" | "/alerts") => {
            let mut response = json_response(
                StatusCode::METHOD_NOT_ALLOWED,
                &serde_json::json!({ "error": "This endpoint accepts GET requests" }),
            );
            response.headers_mut().insert(
                hyper::header::ALLOW,
                hyper::header::HeaderValue::from_static("GET"),
            );
            response
        }
        (Method::GET, "/health") => {
            let state = state.read().await;
            json_response(StatusCode::OK, &health_response(&state, started_at))
        }
        (Method::GET, "/") => discovery_response(),
        _ => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "not found", "path": path }),
        ),
    };
    Ok(response)
}

async fn accounts_response(state: &RwLock<ServerState>) -> Response<ApiBody> {
    let snapshot = {
        let state = state.read().await;
        serde_json::json!({
            "schemaVersion": "caut.v1",
            "generatedAt": chrono::Utc::now(),
            "accounts": state.accounts,
            "lastRefresh": state.last_refresh,
            "errors": state.errors,
        })
    };
    json_response(StatusCode::OK, &snapshot)
}

fn discovery_response() -> Response<ApiBody> {
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "endpoints": [
                { "path": "/usage", "method": "GET", "description": "Cached provider usage" },
                { "path": "/usage/{provider}", "method": "GET", "description": "Cached usage for every monitored account of one provider" },
                { "path": "/usage/{provider}/refresh", "method": "POST", "description": "Request a refresh through the provider scheduler" },
                { "path": "/status/{provider}", "method": "GET", "description": "Cached public service status; provider filter optional" },
                { "path": "/history/{provider}", "method": "GET", "description": "Retained observations and daily summaries for one provider" },
                { "path": "/accounts", "method": "GET", "description": "Last observation of each monitored account" },
                { "path": "/events", "method": "GET", "description": "Stream live usage updates; optional provider filter" },
                { "path": "/history", "method": "GET", "description": "Read bounded retained history; provider, account, days and resolution filters" },
                { "path": "/budget", "method": "GET", "description": "Latest background budget check" },
                { "path": "/cost", "method": "GET", "description": "Local cost scan" },
                { "path": "/session", "method": "GET", "description": "Recent session costs" },
                { "path": "/report", "method": "GET", "description": "Weekly, monthly or custom-period native usage comparison; provider, period, since, until and limit filters" },
                { "path": "/alerts", "method": "GET", "description": "Read-only durable quota or budget detections; exact filters and bounded cursor pagination" },
                { "path": "/health", "method": "GET", "description": "Server and monitoring health" }
            ],
            "versionedPrefix": "/api/v1",
            "version": env!("CARGO_PKG_VERSION"),
        }),
    )
}

fn health_response(state: &ServerState, started_at: std::time::Instant) -> HealthResponse {
    let local_collection = state.local_collection.health();
    HealthResponse {
        status: if !state.errors.is_empty() || local_collection.degraded() {
            "degraded"
        } else if state.last_refresh.is_none() {
            "starting"
        } else {
            "ok"
        },
        version: env!("CARGO_PKG_VERSION"),
        uptime_seconds: started_at.elapsed().as_secs(),
        last_refresh: state.last_refresh,
        refresh_count: state.refresh_count,
        cached_providers: state.payloads.len(),
        cached_errors: state.errors.len(),
        credential_watches: state.credential_watches,
        local_collection,
        auto_switch: Provider::ALL
            .iter()
            .filter_map(|provider| state.automatic_outcomes.get(provider).cloned())
            .collect(),
        last_credential_change: state.last_credential_change,
        circuits: state
            .circuits
            .iter()
            .cloned()
            .map(|mut circuit| {
                if let Some(next) = circuit.next_retry_at {
                    let milliseconds = (next - chrono::Utc::now()).num_milliseconds().max(0);
                    circuit.retry_after_seconds = Some(
                        u64::try_from(milliseconds)
                            .unwrap_or(u64::MAX)
                            .div_ceil(1000),
                    );
                }
                circuit
            })
            .collect(),
    }
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<ApiBody> {
    let json = serde_json::to_string(body)
        .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.to_string());
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header(CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(json)).boxed_unsync())
        .expect("response builder should not fail")
}

fn rate_limited_response(limited: RateLimitExceeded) -> Response<ApiBody> {
    let mut response = json_response(
        StatusCode::TOO_MANY_REQUESTS,
        &serde_json::json!({
            "error": "Rate limit exceeded",
            "retryAfterSeconds": limited.retry_after_seconds,
        }),
    );
    response.headers_mut().insert(
        RETRY_AFTER,
        hyper::header::HeaderValue::from(limited.retry_after_seconds),
    );
    response
}

struct RefreshCompletion<T> {
    provider: Provider,
    generation: u64,
    result: std::result::Result<T, Aborted>,
}

/// Provider futures stay owned by the refresh loop. Dropping or invalidating
/// one cannot leave a detached task writing another login's observations.
struct ProviderRefreshes<T> {
    pending: FuturesUnordered<BoxFuture<'static, RefreshCompletion<T>>>,
    running: HashMap<Provider, AbortHandle>,
    generations: HashMap<Provider, u64>,
    pending_switches: HashSet<Provider>,
    // A received 429 may await alert-history admission. Credential changes
    // cannot admit its replacement before that response establishes cooldown.
    pending_rate_limits: HashSet<(Provider, u64)>,
}

impl<T: Send + 'static> ProviderRefreshes<T> {
    fn new() -> Self {
        Self {
            pending: FuturesUnordered::new(),
            running: HashMap::new(),
            generations: HashMap::new(),
            pending_switches: HashSet::new(),
            pending_rate_limits: HashSet::new(),
        }
    }

    fn credentials_changed(&mut self, provider: Provider, change: CredentialChange) {
        self.invalidate(provider);
        match change {
            CredentialChange::Switch => {
                self.pending_switches.insert(provider);
            }
            CredentialChange::Removed => {
                self.pending_switches.remove(&provider);
            }
            CredentialChange::Refresh => {}
        }
    }

    fn capture_trigger(&self, provider: Provider) -> SnapshotTrigger {
        if self.pending_switches.contains(&provider) {
            SnapshotTrigger::Switch
        } else {
            SnapshotTrigger::Periodic
        }
    }

    fn acknowledge_saved_observations(&mut self, report: &UsageFetchReport) {
        for outcome in &report.outcomes {
            if outcome.snapshot_id.is_some() {
                self.pending_switches.remove(&outcome.provider);
            }
        }
    }

    fn start(&mut self, provider: Provider, fetch: impl Future<Output = T> + Send + 'static) {
        self.invalidate(provider);
        let generation = *self.generations.entry(provider).or_default();
        let (handle, registration) = AbortHandle::new_pair();
        self.running.insert(provider, handle);
        self.pending.push(
            async move {
                RefreshCompletion {
                    provider,
                    generation,
                    result: Abortable::new(fetch, registration).await,
                }
            }
            .boxed(),
        );
    }

    fn invalidate(&mut self, provider: Provider) {
        if let Some(handle) = self.running.remove(&provider) {
            handle.abort();
        }
        let generation = self.generations.entry(provider).or_default();
        *generation = generation.wrapping_add(1);
    }

    fn is_current(&self, completed: &RefreshCompletion<T>) -> bool {
        self.generations.get(&completed.provider) == Some(&completed.generation)
    }

    fn finish(&mut self, completed: RefreshCompletion<T>) -> Option<T> {
        if !self.is_current(&completed) {
            return None;
        }
        self.running.remove(&completed.provider);
        completed.result.ok()
    }
}

/// Configuration changes retire current observations, not historical account
/// summaries. A verified native renewal may already have produced the current
/// selection; preserve that completed generation while retiring its old cache.
fn reconcile_selection<T: Send + 'static>(
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<T>,
    selection: MonitoredSelection,
    current_completion: Option<Provider>,
) -> Vec<Provider> {
    let MonitoredSelection { providers, scopes } = selection;
    let changed: Vec<_> = Provider::ALL
        .iter()
        .copied()
        .filter(|provider| {
            state.selection_scopes.get(provider) != scopes.get(provider)
                || (!scopes.contains_key(provider)
                    && (state.providers.contains(provider)
                        || refreshes.running.contains_key(provider)))
        })
        .collect();
    let now = Instant::now();
    let wall_now = chrono::Utc::now();
    for provider in &changed {
        if current_completion != Some(*provider) {
            refreshes.invalidate(*provider);
        }
        if let Some(circuit) = circuits.get_mut(provider) {
            circuit.cancel_probe();
            circuit.credentials_changed(now);
            if circuit.health(provider.cli_name(), now, wall_now).state
                == crate::storage::CircuitState::Closed
            {
                state.provider_errors.remove(provider);
            }
        } else {
            state.provider_errors.remove(provider);
        }
        state.account_errors.remove(provider);
    }
    state.payloads.retain(|payload| {
        !changed
            .iter()
            .any(|provider| provider.cli_name() == payload.provider)
    });
    if !changed.is_empty()
        && let Err(error) = crate::cli::prompt::invalidate_provider_cache(&changed)
    {
        tracing::warn!("Cannot invalidate previous selection prompt data: {error}");
    }
    retain_selected_provider_data(state, &providers);
    state.local_reports.select(&providers);
    state.local_collection.select(&providers);
    state.providers = providers;
    state.selection_scopes = scopes;
    changed
}

fn reconcile_saved_accounts(
    providers: &[Provider],
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
) -> Option<HashMap<Provider, CredentialChange>> {
    let revisions = match monitored_account_revisions(providers) {
        Ok(revisions) => revisions,
        Err(error) => {
            let changes = providers
                .iter()
                .copied()
                .map(|provider| (provider, CredentialChange::Removed))
                .collect();
            invalidate_refreshes(state, circuits, refreshes, &changes);
            state.refresh_error = Some(format!("Cannot monitor saved accounts: {error}"));
            update_polling_state(state, circuits, Instant::now(), chrono::Utc::now());
            return None;
        }
    };
    let changes = revisions
        .iter()
        .filter(|(provider, revision)| {
            state
                .account_revisions
                .get(*provider)
                .is_some_and(|old| old != *revision)
        })
        .map(|(&provider, _)| (provider, CredentialChange::Refresh))
        .collect();
    state.account_revisions = revisions;
    invalidate_refreshes(state, circuits, refreshes, &changes);
    Some(changes)
}

/// Admit and start independent providers without waiting for their network
/// requests. CLI, daemon and MCP still share observation persistence.
async fn schedule_refreshes(
    usage_args: &crate::cli::args::UsageArgs,
    state: &Arc<RwLock<ServerState>>,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
    watcher: Option<&mut CredentialWatcher>,
    changed_providers: Option<&HashMap<Provider, CredentialChange>>,
    manual_request: Option<&refresh::RefreshRequest>,
) {
    let mut changed_providers = changed_providers.cloned();
    let selection = monitored_selection(usage_args);
    let watch_count = watcher.map_or(0, |watcher| {
        // A temporarily unreadable config does not establish a new provider
        // selection. Preserve native login baselines while fetches are paused.
        match &selection {
            Ok(selection) => update_credential_watches(watcher, &selection.providers),
            Err(_) => watcher.watch_count(),
        }
    });
    // All awaits precede admission. Once a manual request passes its deadline
    // check, no contended lock can delay starting it and sending its receipt.
    let mut state = state.write().await;
    state.credential_watches = watch_count;
    let selection = match selection {
        Ok(selection) => selection,
        Err(error) => {
            reconcile_selection(
                &mut state,
                circuits,
                refreshes,
                MonitoredSelection::default(),
                None,
            );
            state.refresh_error = Some(error.to_string());
            update_polling_state(&mut state, circuits, Instant::now(), chrono::Utc::now());
            drop(state);
            return;
        }
    };
    let providers = selection.providers.clone();
    if usage_args.all_accounts {
        let Some(changes) = reconcile_saved_accounts(&providers, &mut state, circuits, refreshes)
        else {
            return;
        };
        if let Some(selected) = &mut changed_providers {
            selected.extend(changes);
        }
    }
    refreshes
        .pending_switches
        .retain(|provider| providers.contains(provider));
    let selection_known = !state.selection_scopes.is_empty() || state.refresh_error.is_some();
    let selection_changes = reconcile_selection(&mut state, circuits, refreshes, selection, None);
    state.refresh_error = None;
    if selection_known && let Some(selected) = &mut changed_providers {
        for provider in selection_changes {
            selected
                .entry(provider)
                .or_insert(CredentialChange::Refresh);
        }
    }
    for provider in providers {
        let changed = changed_providers
            .as_ref()
            .is_some_and(|changed| changed.contains_key(&provider));
        let manual = manual_request
            .is_some_and(|request| request.provider == provider && request.is_pending());
        if (changed_providers.is_some() && !changed && !manual)
            || refreshes.running.contains_key(&provider)
            || refreshes
                .pending_rate_limits
                .iter()
                .any(|(pending, _)| *pending == provider)
            || !circuits
                .entry(provider)
                .or_default()
                .try_acquire(Instant::now())
        {
            continue;
        }
        // Keep the switch across cooldowns and failed fetches until its first
        // current-generation live observation actually reaches history.
        let trigger = match refreshes.capture_trigger(provider) {
            SnapshotTrigger::Periodic if manual && !changed => SnapshotTrigger::Manual,
            trigger => trigger,
        };
        let mut args = usage_args.clone();
        args.provider = Some(provider.cli_name().to_string());
        refreshes.start(provider, async move {
            fetch_monitored_usage(&args, trigger, provider).await
        });
    }
    update_polling_state(&mut state, circuits, Instant::now(), chrono::Utc::now());
    drop(state);
}

fn retain_selected_provider_data(state: &mut ServerState, providers: &[Provider]) {
    state.payloads.retain(|payload| {
        providers
            .iter()
            .any(|provider| provider.cli_name() == payload.provider)
    });
    state
        .provider_errors
        .retain(|provider, _| providers.contains(provider));
    state
        .account_errors
        .retain(|provider, _| providers.contains(provider));
    state
        .automatic_outcomes
        .retain(|provider, _| providers.contains(provider));
}

/// Admit providers before invoking the fetcher. This boundary lets tests verify
/// that an open circuit makes no request and leaves other providers available.
#[cfg(test)]
async fn poll_providers<F, Fut>(
    providers: &[Provider],
    state: &Arc<RwLock<ServerState>>,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    fetch: F,
) -> bool
where
    F: FnOnce(Vec<Provider>) -> Fut,
    Fut: Future<Output = Result<UsageFetchReport>>,
{
    let now = Instant::now();
    let permitted: Vec<_> = providers
        .iter()
        .copied()
        .filter(|provider| circuits.entry(*provider).or_default().try_acquire(now))
        .collect();
    {
        let mut state = state.write().await;
        state.local_collection.select(providers);
        state.providers = providers.to_vec();
        update_polling_state(&mut state, circuits, now, chrono::Utc::now());
        drop(state);
    }
    if permitted.is_empty() {
        return false;
    }

    let report = fetch(permitted.clone()).await;
    let now = Instant::now();
    let wall_now = chrono::Utc::now();
    let mut state = state.write().await;
    apply_fetch_report(&mut state, circuits, &permitted, report, now, wall_now)
}

fn apply_fetch_report(
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    permitted: &[Provider],
    report: Result<UsageFetchReport>,
    now: Instant,
    wall_now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let refreshed = match report {
        Ok(report) => {
            for provider in permitted {
                let circuit = circuits.entry(*provider).or_default();
                let outcomes: Vec<_> = report
                    .outcomes
                    .iter()
                    .filter(|entry| entry.provider == *provider)
                    .collect();
                state.account_errors.insert(
                    *provider,
                    report
                        .results
                        .errors
                        .iter()
                        .filter(|error| error.starts_with(provider.cli_name()))
                        .cloned()
                        .collect(),
                );
                if outcomes.is_empty() {
                    // Configuration may have changed between selection and
                    // preparation. No outcome means no evidence of recovery.
                    circuit.cancel_probe();
                    continue;
                }
                let succeeded = outcomes.iter().any(|outcome| outcome.error.is_none());
                let error = outcomes
                    .iter()
                    .filter_map(|outcome| outcome.error.as_ref())
                    .max_by_key(|error| (is_rate_limit(error), error.retry_after()));
                if let Some(error) = error.filter(|error| !succeeded || is_rate_limit(error)) {
                    circuit.record_failure(error, now, wall_now);
                } else {
                    circuit.record_success(wall_now);
                }
                if succeeded {
                    state.provider_errors.remove(provider);
                } else if let Some(error) = error {
                    state
                        .provider_errors
                        .insert(*provider, format!("{}: {error}", provider.cli_name()));
                }
            }
            // Selection reconciliation already retires obsolete credentials
            // and source policies. Within that generation, replace individual
            // accounts rather than discarding every sibling of a live result.
            state.payloads.retain_mut(|old| {
                let has_peer = report
                    .results
                    .payloads
                    .iter()
                    .any(|new| old.provider == new.provider);
                if !has_peer {
                    return true;
                }
                if old.observation_scope.is_none()
                    || report
                        .results
                        .payloads
                        .iter()
                        .any(|new| same_account(old, new))
                {
                    return false;
                }
                // Only a failed batch justifies retaining a missing account.
                // Labels alone never authorize merging a previous native login.
                let failure = report
                    .outcomes
                    .iter()
                    .filter(|outcome| outcome.provider.cli_name() == old.provider)
                    .find_map(|outcome| outcome.error.as_ref());
                let Some(error) = failure else {
                    return false;
                };
                mark_cached(
                    old,
                    &format!("Incomplete account refresh: {error}"),
                    wall_now,
                );
                true
            });
            state.payloads.extend(report.results.payloads);
            state.last_refresh = Some(wall_now);
            state.refresh_count = state.refresh_count.saturating_add(1);
            state.refresh_error = None;
            true
        }
        Err(error) => {
            tracing::warn!("Usage refresh failed: {error}");
            for provider in permitted {
                state.account_errors.remove(provider);
                if let Some(circuit) = circuits.get_mut(provider) {
                    circuit.cancel_probe();
                }
                state
                    .provider_errors
                    .insert(*provider, format!("{}: {error}", provider.cli_name()));
            }
            false
        }
    };
    update_polling_state(state, circuits, now, wall_now);
    refreshed
}

const fn is_rate_limit(error: &CautError) -> bool {
    matches!(
        error,
        CautError::RateLimited { .. }
            | CautError::ProviderApiError {
                status_code: Some(429),
                ..
            }
    )
}

fn update_polling_state(
    state: &mut ServerState,
    circuits: &HashMap<Provider, CircuitBreaker>,
    now: Instant,
    wall_now: chrono::DateTime<chrono::Utc>,
) {
    state.circuits = Provider::ALL
        .iter()
        .filter(|provider| state.providers.contains(provider))
        .filter_map(|provider| {
            circuits
                .get(provider)
                .map(|circuit| circuit.health(provider.cli_name(), now, wall_now))
        })
        .collect();
    state.errors = Provider::ALL
        .iter()
        .flat_map(|provider| match state.account_errors.get(provider) {
            Some(errors) if !errors.is_empty() => errors.clone(),
            _ => state
                .provider_errors
                .get(provider)
                .cloned()
                .into_iter()
                .collect(),
        })
        .chain(state.refresh_error.iter().cloned())
        .collect();
    let errors = &state.provider_errors;
    let refresh_error = state.refresh_error.as_ref();
    for payload in &mut state.payloads {
        let error = Provider::from_cli_name(&payload.provider)
            .ok()
            .and_then(|provider| errors.get(&provider))
            .or(refresh_error);
        if let Some(error) = error {
            mark_cached(payload, error, wall_now);
        }
    }
    state.events.changed();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialChange {
    Switch,
    Refresh,
    Removed,
}

/// Coalesce credential events per provider. Refreshes preserve a pending switch,
/// while the final logout or login determines which identity is still present.
fn credential_events(
    events: impl IntoIterator<Item = WatchEvent>,
) -> HashMap<Provider, CredentialChange> {
    let mut changes = HashMap::new();
    for event in events {
        match event {
            WatchEvent::AccountSwitch { provider, .. } => {
                changes.insert(provider, CredentialChange::Switch);
            }
            WatchEvent::TokenRefresh { provider, .. } => {
                changes.entry(provider).or_insert(CredentialChange::Refresh);
            }
            WatchEvent::CredentialsRemoved { provider, .. } => {
                changes.insert(provider, CredentialChange::Removed);
            }
            WatchEvent::Error { message, .. } => tracing::warn!("Credential watcher: {message}"),
        }
    }
    changes
}

fn invalidate_credentials(
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    changes: &HashMap<Provider, CredentialChange>,
    now: Instant,
    wall_now: chrono::DateTime<chrono::Utc>,
) {
    for provider in changes.keys() {
        let circuit = circuits.entry(*provider).or_default();
        circuit.credentials_changed(now);
        if circuit.health(provider.cli_name(), now, wall_now).state
            == crate::storage::CircuitState::Closed
        {
            state.provider_errors.remove(provider);
        }
        state.account_errors.remove(provider);
    }
    // An old login's data cannot be reused as the newly selected account.
    state.payloads.retain(|payload| {
        !changes
            .keys()
            .any(|provider| provider.cli_name() == payload.provider)
    });
    state.last_credential_change = Some(wall_now);
    update_polling_state(state, circuits, now, wall_now);
}

fn pending_credential_changes(
    watcher: Option<&CredentialWatcher>,
    all_accounts: bool,
) -> HashMap<Provider, CredentialChange> {
    let mut changes = watcher.map_or_else(HashMap::new, |watcher| {
        let mut changes = credential_events(std::iter::from_fn(|| watcher.try_recv().ok()));
        changes.retain(|provider, _| watcher.is_watching(*provider));
        changes
    });
    if all_accounts
        && !changes.is_empty()
        && let Ok(store) =
            crate::storage::TokenAccountStore::load(&AppPaths::new().token_accounts_file())
    {
        // Local login events do not switch the independently saved accounts.
        changes.retain(|provider, _| store.get_all(*provider).is_empty());
    }
    changes
}

fn invalidate_refreshes(
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
    changes: &HashMap<Provider, CredentialChange>,
) {
    if changes.is_empty() {
        return;
    }
    for (provider, change) in changes {
        refreshes.credentials_changed(*provider, *change);
        if let Some(circuit) = circuits.get_mut(provider) {
            circuit.cancel_probe();
        }
    }
    let providers: Vec<_> = changes.keys().copied().collect();
    if let Err(error) = crate::cli::prompt::invalidate_cache(&providers) {
        tracing::warn!("Cannot invalidate old login prompt data: {error}");
    }
    invalidate_credentials(state, circuits, changes, Instant::now(), chrono::Utc::now());
}

fn completion_matches_selection(
    completed: &RefreshCompletion<Result<PendingUsageReport>>,
    selection: &Result<MonitoredSelection>,
) -> bool {
    let (Ok(Ok(report)), Ok(selection)) = (&completed.result, selection) else {
        return false;
    };
    report
        .monitored_scopes()
        .get(&completed.provider)
        .is_some_and(|captured| Some(captured) == selection.scopes.get(&completed.provider))
}

fn enqueue_refresh_completion(
    completed: RefreshCompletion<Result<PendingUsageReport>>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
    ready: &mut VecDeque<RefreshCompletion<Result<PendingUsageReport>>>,
) {
    if let Ok(Ok(report)) = &completed.result
        && report.rate_limit_error().is_some()
    {
        refreshes
            .pending_rate_limits
            .insert((completed.provider, completed.generation));
    }
    ready.push_back(completed);
}

/// This whole handoff is synchronous under the state lock. In particular, no
/// queued login change can be handled between checking the generation and
/// writing/publishing that generation's observations.
fn finish_refresh(
    completed: RefreshCompletion<Result<PendingUsageReport>>,
    usage_args: &crate::cli::args::UsageArgs,
    state: &mut ServerState,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
    changes: &mut HashMap<Provider, CredentialChange>,
) -> bool {
    let provider = completed.provider;
    let generation_current = refreshes.is_current(&completed);
    let selection = monitored_selection(usage_args);
    let selection_current =
        generation_current && completion_matches_selection(&completed, &selection);
    if let Ok(Ok(report)) = &completed.result {
        // A superseded fetch cannot infer a new switch from its obsolete
        // credential scope, especially after the watcher already saw a logout.
        if generation_current {
            for provider in report.changed_providers() {
                changes.entry(provider).or_insert(CredentialChange::Switch);
            }
            if let Some(provider) = report.changed_account_registry() {
                changes.entry(provider).or_insert(CredentialChange::Refresh);
            }
        }
        if (!selection_current || changes.contains_key(&provider))
            && let Some(error) = report.rate_limit_error()
        {
            circuits.entry(provider).or_default().record_failure(
                error,
                Instant::now(),
                chrono::Utc::now(),
            );
            state
                .provider_errors
                .insert(provider, format!("{}: {error}", provider.cli_name()));
        }
    }
    if refreshes
        .pending_rate_limits
        .remove(&(provider, completed.generation))
        && !generation_current
    {
        // Retry selection only after preserving the old response's cooldown.
        changes.entry(provider).or_insert(CredentialChange::Refresh);
    }
    invalidate_refreshes(state, circuits, refreshes, changes);
    let selection = match selection {
        Ok(selection) => selection,
        Err(error) => {
            let affected = reconcile_selection(
                state,
                circuits,
                refreshes,
                MonitoredSelection::default(),
                None,
            );
            for provider in affected {
                changes.entry(provider).or_insert(CredentialChange::Refresh);
            }
            state.refresh_error = Some(error.to_string());
            update_polling_state(state, circuits, Instant::now(), chrono::Utc::now());
            return false;
        }
    };
    let affected = reconcile_selection(
        state,
        circuits,
        refreshes,
        selection,
        selection_current.then_some(provider),
    );
    // Selection notifications schedule a retry; they do not fabricate a
    // credential-change timestamp or an account-switch history event.
    for provider in affected {
        if provider != completed.provider || !selection_current {
            changes.entry(provider).or_insert(CredentialChange::Refresh);
        }
    }
    if generation_current && matches!(&completed.result, Ok(Ok(_))) && !selection_current {
        // Compare with the actual captured request as well as the last selected
        // state. A policy can change and change back while a request is pending.
        refreshes.invalidate(provider);
        changes.entry(provider).or_insert(CredentialChange::Refresh);
    }
    state.refresh_error = None;
    let Some(report) = refreshes.finish(completed) else {
        update_polling_state(state, circuits, Instant::now(), chrono::Utc::now());
        return false;
    };
    let report = report.map(PendingUsageReport::commit);
    if let Ok(committed) = &report {
        refreshes.acknowledge_saved_observations(committed);
        observe_automatic_switch(state, usage_args, provider, committed);
    }
    apply_fetch_report(
        state,
        circuits,
        &[provider],
        report,
        Instant::now(),
        chrono::Utc::now(),
    )
}

fn observe_automatic_switch(
    state: &mut ServerState,
    usage_args: &crate::cli::args::UsageArgs,
    provider: Provider,
    report: &UsageFetchReport,
) {
    let outcome = automatic::monitor_config(usage_args)
        .ok()
        .and_then(|config| automatic::observe(usage_args, &config, provider, report, "daemon"));
    if let Some(outcome) = outcome {
        if state.automatic_outcomes.get(&provider) != Some(&outcome) && outcome.status != "healthy"
        {
            outcome.log();
        }
        state.automatic_outcomes.insert(provider, outcome);
    } else {
        state.automatic_outcomes.remove(&provider);
    }
}

/// Poll credentials while provider futures remain in flight. Each result is
/// committed by this owning loop only while its credential generation is current.
async fn request_refresh(
    request: &refresh::RefreshRequest,
    usage_args: &crate::cli::args::UsageArgs,
    state: &Arc<RwLock<ServerState>>,
    circuits: &mut HashMap<Provider, CircuitBreaker>,
    refreshes: &mut ProviderRefreshes<Result<PendingUsageReport>>,
    watcher: Option<&mut CredentialWatcher>,
) -> refresh::Admission {
    let provider = request.provider;
    let changes = {
        let mut state = state.write().await;
        let changes = pending_credential_changes(watcher.as_deref(), usage_args.all_accounts);
        if !changes.is_empty() {
            invalidate_refreshes(&mut state, circuits, refreshes, &changes);
        }
        changes
    };
    let already_running = refreshes.running.contains_key(&provider);
    // Real credential events remain independent of a caller's deadline. The
    // scheduler admits synthetic manual work only while its reply is pending.
    schedule_refreshes(
        usage_args,
        state,
        circuits,
        refreshes,
        watcher,
        Some(&changes),
        Some(request),
    )
    .await;
    if !request.is_pending() {
        return refresh::Admission::Unavailable;
    }
    if refreshes.running.contains_key(&provider) {
        return if already_running {
            refresh::Admission::InFlight
        } else {
            refresh::Admission::Scheduled
        };
    }
    if !state.read().await.providers.contains(&provider) {
        return refresh::Admission::NotMonitored;
    }
    if let Some(circuit) = circuits.get(&provider) {
        let health = circuit.health(provider.cli_name(), Instant::now(), chrono::Utc::now());
        if let Some(seconds) = health.retry_after_seconds {
            return refresh::Admission::Cooldown {
                seconds: seconds.max(1),
                rate_limited: health.last_failure_kind
                    == Some(crate::core::circuit_breaker::FailureKind::RateLimited),
            };
        }
    }
    refresh::Admission::Unavailable
}

#[allow(clippy::too_many_lines)] // Keep credential checks, commit boundaries and ordered alert admission in one state machine.
fn spawn_refresh_task(
    state: Arc<RwLock<ServerState>>,
    refresh_interval: Duration,
    usage_args: crate::cli::args::UsageArgs,
    mut watcher: Option<CredentialWatcher>,
    mut quota_alerts: Option<QuotaAlertMonitor>,
    mut requests: tokio::sync::mpsc::Receiver<refresh::RefreshRequest>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(refresh_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut credential_timer = interval(Duration::from_millis(200));
        credential_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut saved_watcher = if usage_args.all_accounts {
            Some(SavedAccountWatcher::new(
                AppPaths::new().token_accounts_file(),
                &state.read().await.providers,
            ))
        } else {
            None
        };
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let mut ready: VecDeque<RefreshCompletion<Result<PendingUsageReport>>> = VecDeque::new();
        let mut alerts = quota_alerts.as_ref().map(QuotaAlertMonitor::sink);
        let mut alert_admission: Option<QuotaAlertPermit> = None;
        loop {
            // Keep collecting network responses during notification-history
            // contention. A current completion retains its provider's running
            // slot; retired generations are drained without alert admission.
            // Thus credential churn cannot grow a second unbounded work queue
            // or erase a received Retry-After while storage is unavailable.
            let completable = if alerts.is_none() || alert_admission.is_some() {
                (!ready.is_empty()).then_some(0)
            } else {
                ready.iter().position(|completed| {
                    !refreshes.is_current(completed) || !matches!(&completed.result, Ok(Ok(_)))
                })
            };
            if let Some(index) = completable {
                let completed = ready.remove(index).expect("ready completion");
                let provider = completed.provider;
                let (published, changed, payloads) = {
                    let mut state = state.write().await;
                    // Admission can wait, so recheck credentials only after
                    // obtaining the state lock, immediately before commit.
                    let mut changed =
                        pending_credential_changes(watcher.as_ref(), usage_args.all_accounts);
                    let published = finish_refresh(
                        completed,
                        &usage_args,
                        &mut state,
                        &mut circuits,
                        &mut refreshes,
                        &mut changed,
                    );
                    let payloads = if published {
                        state
                            .payloads
                            .iter()
                            .filter(|payload| payload.provider == provider.cli_name())
                            .cloned()
                            .collect()
                    } else {
                        Vec::new()
                    };
                    drop(state);
                    (published, changed, payloads)
                };
                if !payloads.is_empty()
                    && let Some(admission) = alert_admission.take()
                {
                    admission.submit(payloads, chrono::Utc::now());
                }
                if !changed.is_empty() {
                    schedule_refreshes(
                        &usage_args,
                        &state,
                        &mut circuits,
                        &mut refreshes,
                        watcher.as_mut(),
                        Some(&changed),
                        None,
                    )
                    .await;
                }
                if published {
                    match HistoryStore::open(&AppPaths::new().history_db_file())
                        .and_then(|store| store.get_account_summaries())
                    {
                        Ok(accounts) => state.write().await.accounts = accounts,
                        Err(error) => tracing::warn!("Account history unavailable: {error}"),
                    }
                }
                continue;
            }
            tokio::select! {
                // Consume already completed responses first so a received 429
                // establishes its cooldown even when a switch is also pending.
                biased;
                Some(completed) = refreshes.pending.next(), if !refreshes.pending.is_empty() => {
                    enqueue_refresh_completion(completed, &mut refreshes, &mut ready);
                }
                () = async {
                    match &alerts {
                        Some(alerts) => alerts.closed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Keep draining already detected alerts below, but stop
                    // retaining admission to a worker that can no longer receive.
                    alerts = None;
                    alert_admission = None;
                }
                admission = async {
                    match &alerts {
                        Some(alerts) => alerts.reserve().await,
                        None => std::future::pending().await,
                    }
                }, if alert_admission.is_none() => {
                    match admission {
                        Ok(admission) => alert_admission = Some(admission),
                        Err(error) => {
                            tracing::warn!("{error}");
                            alerts = None;
                        }
                    }
                }
                detections = async {
                    match &mut quota_alerts {
                        Some(monitor) => monitor.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match detections {
                        Ok(detections) => {
                            for alert in detections {
                                eprintln!("{}", alert.message());
                            }
                        }
                        Err(error) => {
                            eprintln!("{error}");
                            quota_alerts = None;
                            alerts = None;
                            alert_admission = None;
                        }
                    }
                }
                _ = credential_timer.tick() => {
                    let saved_changed = saved_watcher
                        .as_mut()
                        .is_some_and(SavedAccountWatcher::changed);
                    let changed = {
                        let mut state = state.write().await;
                        let changed = pending_credential_changes(watcher.as_ref(), usage_args.all_accounts);
                        invalidate_refreshes(&mut state, &mut circuits, &mut refreshes, &changed);
                        changed
                    };
                    // File events only wake selection reconciliation. Registry
                    // timestamps and native UI metadata cannot force API calls,
                    // erase a Retry-After, or invalidate an unchanged sibling.
                    if saved_changed || !changed.is_empty() {
                        schedule_refreshes(&usage_args, &state, &mut circuits, &mut refreshes, watcher.as_mut(), Some(&changed), None).await;
                    }
                    if let Some(watcher) = &mut saved_watcher {
                        update_saved_account_watches(watcher, &*state.read().await);
                    }
                }
                _ = ticker.tick() => {
                    schedule_refreshes(&usage_args, &state, &mut circuits, &mut refreshes, watcher.as_mut(), None, None).await;
                }
                Some(request) = requests.recv() => {
                    // A timed-out or disconnected HTTP caller cannot leave
                    // a queued refresh to start later without a recipient.
                    if request.is_pending() {
                        let admission = request_refresh(&request, &usage_args, &state, &mut circuits, &mut refreshes, watcher.as_mut()).await;
                        let _ = request.reply.send(admission);
                    }
                }
            }
        }
    })
}

fn update_saved_account_watches(watcher: &mut SavedAccountWatcher, state: &ServerState) {
    // A failed selection retires displayed data but does not establish a new
    // set of native sources. Keep those watches so recovery can wake the daemon
    // before the next periodic refresh, as with ambient credential watches.
    if state.refresh_error.is_none() {
        watcher.select_providers(&state.providers);
    }
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<RwLock<ServerState>>,
    started_at: std::time::Instant,
    registration: &Registration,
    auth: ApiAuth,
    limits: Arc<Mutex<ApiRateLimiter>>,
) {
    let shutdown = wait_for_shutdown();
    tokio::pin!(shutdown);
    let stop_requested = registration.shutdown_requested();
    tokio::pin!(stop_requested);
    loop {
        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((stream, peer_addr)) => {
                        let state = Arc::clone(&state);
                        let limits = Arc::clone(&limits);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |req| {
                                handle_request(
                                    req,
                                    Arc::clone(&state),
                                    started_at,
                                    auth,
                                    Arc::clone(&limits),
                                    peer_addr.ip(),
                                )
                            });
                            if let Err(error) = http1::Builder::new()
                                .serve_connection(io, service)
                                .await
                            {
                                tracing::warn!(%peer_addr, %error, "Connection error");
                            }
                        });
                    }
                    Err(error) => tracing::warn!(%error, "Accept error"),
                }
            }
            () = &mut shutdown => break,
            () = &mut stop_requested => break,
        }
    }
}

/// Start the HTTP server with local-login monitoring.
///
/// # Errors
/// Returns an error for invalid configuration or if the listener or discovery
/// file cannot be created. Provider failures remain visible through the API.
pub async fn execute(args: &ServeArgs) -> Result<()> {
    if args.interval == 0 {
        return Err(CautError::Config(
            "Refresh interval must be greater than 0 seconds".into(),
        ));
    }
    let ip = args
        .bind
        .parse()
        .map_err(|error| CautError::Config(format!("Invalid bind address: {error}")))?;
    let auth = ApiAuth::for_bind(
        ip,
        load_api_token(args.api_token_file.as_deref())?.as_deref(),
    )?;
    let usage_args = args.to_usage_args();
    usage_args.validate()?;
    if args.all_accounts
        && matches!(
            usage_args.effective_source(),
            crate::core::fetch_plan::SourceMode::Cli | crate::core::fetch_plan::SourceMode::Local
        )
    {
        return Err(CautError::Config(
            "--all-accounts requires a source that can use saved credentials".into(),
        ));
    }
    let providers = resolve_usage_providers(&usage_args)?;
    let config = crate::storage::config::Config::load_for_invocation()?;
    automatic::validate_monitor(&usage_args, &config)?;
    let limits = Arc::new(Mutex::new(ApiRateLimiter::new(&config.api.rate_limit)?));
    let notifications_enabled = config.notifications.enabled;
    let quota_alerts = QuotaAlerts::persistent(config.notifications, AlertOrigin::Daemon);
    let alert_delivery = quota_alerts.budget_delivery();
    let quota_alerts = notifications_enabled
        .then(|| QuotaAlertMonitor::start(quota_alerts))
        .transpose()?;
    let paths = AppPaths::new();
    paths.ensure_dirs()?;
    let addr = SocketAddr::new(ip, args.port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| CautError::Config(format!("Failed to bind to {addr}: {error}")))?;
    let addr = listener.local_addr()?;

    let watcher = watch_credentials(&providers);
    let budget_monitor = BudgetMonitor::start(
        AlertOrigin::Daemon,
        alert_delivery,
        notifications_enabled,
        true,
    );
    let (refresh_requests, requests) = refresh::channel();
    let local_collection = Arc::new(collection::LocalCollection::default());
    local_collection.select(&providers);
    let state = Arc::new(RwLock::new(ServerState {
        providers,
        local_collection: Arc::clone(&local_collection),
        local_reports: Arc::new(reports::LocalReports::new(Duration::from_secs(
            args.interval,
        ))),
        refresh_requests: Some(refresh_requests),
        budget: budget_monitor.status(),
        credential_watches: watcher.as_ref().map_or(0, CredentialWatcher::watch_count),
        accounts: HistoryStore::open(&paths.history_db_file())
            .and_then(|store| store.get_account_summaries())
            .unwrap_or_default(),
        ..Default::default()
    }));
    let started_at = std::time::Instant::now();
    let registration = Registration::publish(args.pid_file.as_deref(), addr)?;
    eprintln!("caut server listening on http://{addr}");
    eprintln!(
        "Endpoints: /usage /status /history /accounts /events /budget /cost /session /health"
    );
    let refresh_task = spawn_refresh_task(
        Arc::clone(&state),
        Duration::from_secs(args.interval),
        usage_args,
        watcher,
        quota_alerts,
        requests,
    );
    tokio::select! {
        () = accept_loop(listener, Arc::clone(&state), started_at, &registration, auth, limits) => {}
        () = monitor_budget_status(&state, budget_monitor.subscribe()) => unreachable!("budget monitoring continues until shutdown"),
        () = local_collection.monitor(Duration::from_secs(args.interval)) => unreachable!("receipt collection continues until shutdown"),
    }
    refresh_task.abort();
    let _ = refresh_task.await;
    Ok(())
}

fn watch_credentials(providers: &[Provider]) -> Option<CredentialWatcher> {
    match CredentialWatcher::new() {
        Ok(mut watcher) => {
            update_credential_watches(&mut watcher, providers);
            Some(watcher)
        }
        Err(error) => {
            tracing::warn!("Credential watching unavailable; using periodic refreshes: {error}");
            None
        }
    }
}

fn update_credential_watches(watcher: &mut CredentialWatcher, providers: &[Provider]) -> usize {
    if let Err(error) = watcher.select_providers(providers) {
        tracing::warn!("Cannot update credential watches: {error}");
    }
    watcher.watch_count()
}

async fn monitor_budget_status(
    state: &RwLock<ServerState>,
    mut updates: tokio::sync::watch::Receiver<Arc<MonitoredBudget>>,
) {
    loop {
        let budget = Arc::clone(&updates.borrow_and_update());
        state.write().await.budget = budget;
        if updates.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::api_rate_limit::ApiRateLimitConfig;
    use clap::Parser;
    use http_body_util::BodyExt;

    fn default_limits() -> Arc<Mutex<ApiRateLimiter>> {
        Arc::new(Mutex::new(
            ApiRateLimiter::new(&ApiRateLimitConfig::default()).unwrap(),
        ))
    }

    struct CostEnvVar {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl CostEnvVar {
        fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            assert!(crate::test_utils::env_lock_held());
            let previous = std::env::var_os(name);
            // SAFETY: the shared environment lock stays held until Drop restores
            // every override, including when an assertion fails.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(name, value);
            }
            Self { name, previous }
        }
    }

    impl Drop for CostEnvVar {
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

    fn write_local_report_fixtures(directory: &std::path::Path) {
        let chats = directory.join(".gemini/tmp/project/chats");
        std::fs::create_dir_all(&chats).unwrap();
        let header = serde_json::json!({"sessionId": "gemini-http-session"});
        let message = serde_json::json!({
            "id": "gemini-http-response",
            "type": "gemini",
            "timestamp": chrono::Utc::now(),
            "model": "gemini-2.5-flash",
            "tokens": {"input": 1000, "output": 100, "cached": 200,
                       "thoughts": 50, "tool": 0, "total": 1150}
        });
        std::fs::write(
            chats.join("session.jsonl"),
            format!("{header}\n{message}\n"),
        )
        .unwrap();
        let claude_logs = directory.join("claude/projects/other");
        std::fs::create_dir_all(&claude_logs).unwrap();
        std::fs::write(
            claude_logs.join("other.jsonl"),
            serde_json::json!({
                "type": "assistant", "sessionId": "claude-http-session",
                "timestamp": chrono::Utc::now(),
                "message": {"id": "claude-http-response", "model": "claude-sonnet-4-5",
                            "usage": {"input_tokens": 400, "output_tokens": 20}}
            })
            .to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn local_report_routes_scan_only_selected_providers_and_preserve_empty_selections() {
        let _environment = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let _gemini = CostEnvVar::set("GEMINI_CLI_HOME", directory.path());
        let _sandbox = CostEnvVar::set("SANDBOX", "");
        let _pricing = CostEnvVar::set("CAUT_PRICING_PATH", "");
        let _config = CostEnvVar::set("CAUT_CONFIG_DIR", directory.path().join("config"));
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _data = CostEnvVar::set("CAUT_DATA_DIR", directory.path().join("data"));
        let _claude = CostEnvVar::set("CLAUDE_CONFIG_DIR", directory.path().join("claude"));
        let _codex = CostEnvVar::set("CODEX_HOME", directory.path().join("codex"));
        write_local_report_fixtures(directory.path());
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Gemini],
            ..ServerState::default()
        }));

        for route in ["/cost", "/api/v1/cost"] {
            let response = handle_request(
                Request::builder()
                    .uri(route)
                    .header(HOST, "localhost")
                    .body(())
                    .unwrap(),
                Arc::clone(&state),
                Instant::now(),
                ApiAuth::default(),
                default_limits(),
                IpAddr::from([127, 0, 0, 1]),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{route}");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
            assert_eq!(response.headers()["x-caut-report-cache"], "fresh");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let output: crate::core::models::RobotOutput<Vec<crate::core::models::CostPayload>> =
                serde_json::from_slice(&bytes).unwrap();
            assert_eq!(output.command, "cost");
            assert!(output.errors.is_empty(), "{route}: {:?}", output.errors);
            assert_eq!(output.data.len(), 1, "{route}");
            let cost = &output.data[0];
            assert_eq!(cost.provider, "gemini");
            assert_eq!(cost.last_30_days_tokens, Some(1150));
            crate::assert_float_eq!(cost.last_30_days_cost_usd.unwrap(), 0.000_621, 1e-12);
            assert_eq!(cost.source_issues, Vec::<String>::new());
        }

        for selected in [
            vec![Provider::Gemini],
            vec![Provider::Claude, Provider::Gemini],
            vec![Provider::Claude],
            vec![Provider::Zai],
        ] {
            state.write().await.providers.clone_from(&selected);
            for route in ["/session", "/api/v1/session"] {
                let response = handle_request(
                    Request::builder()
                        .uri(route)
                        .header(HOST, "localhost")
                        .body(())
                        .unwrap(),
                    Arc::clone(&state),
                    Instant::now(),
                    ApiAuth::default(),
                    default_limits(),
                    IpAddr::from([127, 0, 0, 1]),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{route}: {selected:?}");
                assert_eq!(response.headers()["x-caut-report-cache"], "fresh");
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let output: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(output["command"], "session");
                assert_eq!(output["coverageComplete"], true, "{output}");
                assert!(output["errors"].is_null(), "{output}");
                let sessions = output["sessions"].as_array().unwrap();
                let expected: Vec<_> = selected
                    .iter()
                    .filter(|provider| provider.supports_cost_scan())
                    .collect();
                assert_eq!(sessions.len(), expected.len(), "{output}");
                for provider in expected {
                    assert_eq!(
                        sessions
                            .iter()
                            .filter(|session| session["provider"] == provider.cli_name())
                            .count(),
                        1,
                        "{output}"
                    );
                }
            }
        }
        let empty_cost = reports::response(reports::Kind::Cost, state).await;
        assert_eq!(empty_cost.status(), StatusCode::OK);
        let bytes = empty_cost.into_body().collect().await.unwrap().to_bytes();
        let output: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(output["data"], serde_json::json!([]));
        assert_eq!(output["errors"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn manual_refresh_coalesces_and_obeys_provider_cooldowns() {
        let _environment = crate::test_utils::lock_env();
        let args = crate::cli::args::UsageArgs::parse_from(["usage", "--provider", "codex"]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let (request, _receiver) = manual_request(Provider::Codex);
        let (other_request, _other_receiver) = manual_request(Provider::Claude);
        assert_eq!(
            request_refresh(&request, &args, &state, &mut circuits, &mut refreshes, None).await,
            refresh::Admission::Scheduled
        );
        let generation = refreshes.generations[&Provider::Codex];
        assert_eq!(
            request_refresh(&request, &args, &state, &mut circuits, &mut refreshes, None).await,
            refresh::Admission::InFlight
        );
        assert_eq!(refreshes.generations[&Provider::Codex], generation);
        assert_eq!(refreshes.pending.len(), 1);
        assert_eq!(
            request_refresh(
                &other_request,
                &args,
                &state,
                &mut circuits,
                &mut refreshes,
                None
            )
            .await,
            refresh::Admission::NotMonitored
        );
        assert_eq!(refreshes.pending.len(), 1);

        refreshes.credentials_changed(Provider::Codex, CredentialChange::Switch);
        let circuit = circuits.get_mut(&Provider::Codex).unwrap();
        circuit.record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(180)),
                message: "back off".into(),
            },
            Instant::now(),
            chrono::Utc::now(),
        );
        let result =
            request_refresh(&request, &args, &state, &mut circuits, &mut refreshes, None).await;
        assert!(matches!(
            result,
            refresh::Admission::Cooldown {
                seconds: 1..=180,
                rate_limited: true
            }
        ));
        assert!(refreshes.running.is_empty());
        assert_eq!(
            refreshes.pending.len(),
            1,
            "cooldown must not add a provider request"
        );
        assert_eq!(
            refreshes.capture_trigger(Provider::Codex),
            SnapshotTrigger::Switch
        );
        assert_eq!(state.read().await.refresh_count, 0);
    }

    fn manual_request(
        provider: Provider,
    ) -> (
        refresh::RefreshRequest,
        tokio::sync::oneshot::Receiver<refresh::Admission>,
    ) {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        (
            refresh::RefreshRequest {
                provider,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                reply,
            },
            receiver,
        )
    }

    #[tokio::test]
    async fn expired_manual_requests_cannot_acquire_circuits_after_waiting_for_state() {
        let _environment = crate::test_utils::lock_env();
        let args = crate::cli::args::UsageArgs::parse_from(["usage", "--provider", "codex"]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let (mut request, _receiver) = manual_request(Provider::Codex);
        request.deadline = tokio::time::Instant::now() + Duration::from_millis(20);
        let held = state.write().await;
        let release = async {
            tokio::time::sleep_until(request.deadline + Duration::from_millis(5)).await;
            drop(held);
        };
        let admission =
            request_refresh(&request, &args, &state, &mut circuits, &mut refreshes, None);
        let (admission, ()) = tokio::join!(admission, release);
        assert_eq!(admission, refresh::Admission::Unavailable);
        assert!(refreshes.running.is_empty());
        assert!(refreshes.pending.is_empty());
        assert!(circuits.is_empty(), "expired work must not acquire a probe");

        // A real login change still schedules work even if the coincident
        // manual caller expired, and retains its switch provenance.
        let changes = [(Provider::Codex, CredentialChange::Switch)].into();
        refreshes.credentials_changed(Provider::Codex, CredentialChange::Switch);
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            Some(&changes),
            Some(&request),
        )
        .await;
        assert!(refreshes.running.contains_key(&Provider::Codex));
        assert_eq!(
            refreshes.capture_trigger(Provider::Codex),
            SnapshotTrigger::Switch
        );
    }

    #[tokio::test]
    async fn refresh_http_route_uses_the_shared_auth_boundary_and_scheduler() {
        let (sender, mut receiver) = refresh::channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        let auth = ApiAuth::for_bind("127.0.0.1".parse().unwrap(), Some("refresh-token")).unwrap();
        let denied = handle_request(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/usage/codex/refresh")
                .body(())
                .unwrap(),
            Arc::clone(&state),
            Instant::now(),
            auth,
            default_limits(),
            "127.0.0.1".parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert!(receiver.try_recv().is_err());
        let request = handle_request(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/usage/codex/refresh")
                .header(AUTHORIZATION, "Bearer refresh-token")
                .header(HOST, "dashboard.example")
                .header(hyper::header::ORIGIN, "https://dashboard.example")
                .header("sec-fetch-site", "same-origin")
                .body(())
                .unwrap(),
            state,
            Instant::now(),
            auth,
            default_limits(),
            "127.0.0.1".parse().unwrap(),
        );
        let scheduler = async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.provider, Provider::Codex);
            request.reply.send(refresh::Admission::Scheduled).unwrap();
        };
        let (response, ()) = tokio::join!(request, scheduler);
        assert_eq!(
            response.unwrap().status(),
            StatusCode::ACCEPTED,
            "verified bearer clients can use an HTTPS reverse proxy"
        );
    }

    #[tokio::test]
    async fn browser_refresh_requests_cannot_cross_the_loopback_mutation_boundary() {
        let (sender, mut receiver) = refresh::channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        for (origin, site) in [
            (Some("https://example.invalid"), None),
            (Some("null"), None),
            (Some("http://localhost:19486"), Some("same-site")),
            (Some("http://localhost:19485"), Some("cross-site")),
            (None, Some("cross-site")),
            (None, Some("same-site")),
        ] {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/api/v1/usage/codex/refresh")
                .header(HOST, "localhost:19485");
            if let Some(origin) = origin {
                request = request.header(hyper::header::ORIGIN, origin);
            }
            if let Some(site) = site {
                request = request.header("sec-fetch-site", site);
            }
            let response = handle_request(
                request.body(()).unwrap(),
                Arc::clone(&state),
                Instant::now(),
                ApiAuth::default(),
                default_limits(),
                "127.0.0.1".parse().unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{origin:?} {site:?}"
            );
            assert!(
                receiver.try_recv().is_err(),
                "rejected POST must not enqueue work"
            );
        }
        for origin in [None, Some("http://localhost:19485")] {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/api/v1/usage/codex/refresh")
                .header(HOST, "localhost:19485");
            if let Some(origin) = origin {
                request = request
                    .header(hyper::header::ORIGIN, origin)
                    .header("sec-fetch-site", "same-origin");
            }
            let response = handle_request(
                request.body(()).unwrap(),
                Arc::clone(&state),
                Instant::now(),
                ApiAuth::default(),
                default_limits(),
                "127.0.0.1".parse().unwrap(),
            );
            let scheduler = async {
                let request = receiver.recv().await.unwrap();
                request.reply.send(refresh::Admission::Scheduled).unwrap();
            };
            let (response, ()) = tokio::join!(response, scheduler);
            assert_eq!(response.unwrap().status(), StatusCode::ACCEPTED);
        }
        let response = handle_request(
            Request::builder()
                .uri("/api/v1/usage/codex")
                .header(HOST, "localhost:19485")
                .header(hyper::header::ORIGIN, "https://example.invalid")
                .body(())
                .unwrap(),
            state,
            Instant::now(),
            ApiAuth::default(),
            default_limits(),
            "127.0.0.1".parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "read routes remain unchanged"
        );
    }

    #[test]
    fn remote_listeners_require_authentication() {
        for ip in ["127.0.0.1", "127.0.0.2", "::1"] {
            assert!(ApiAuth::for_bind(ip.parse().unwrap(), None).is_ok());
        }
        for ip in ["0.0.0.0", "::", "192.0.2.1", "2001:db8::1"] {
            assert!(ApiAuth::for_bind(ip.parse().unwrap(), None).is_err());
            assert!(ApiAuth::for_bind(ip.parse().unwrap(), Some("secret-token")).is_ok());
        }
    }

    #[test]
    fn authentication_requires_one_matching_bearer_token() {
        let auth = ApiAuth::for_bind("127.0.0.1".parse().unwrap(), Some("secret-token")).unwrap();
        assert!(!auth.allows(&HeaderMap::new()));
        for (value, expected) in [
            ("Bearer secret-token", true),
            ("bearer secret-token", true),
            ("BEARER  secret-token", true),
            ("Bearer Secret-token", false),
            ("Bearer secret-tokeN", false),
            ("Bearer secret-token-extra", false),
            ("Basic secret-token", false),
            ("Bearer", false),
            ("Bearer ", false),
            ("Bearer secret-token ", false),
            ("Bearer secret-token, Bearer secret-token", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, value.parse().unwrap());
            assert_eq!(auth.allows(&headers), expected, "{value}");
        }
        let mut headers = HeaderMap::new();
        headers.append(AUTHORIZATION, "Bearer secret-token".parse().unwrap());
        headers.append(AUTHORIZATION, "Bearer secret-token".parse().unwrap());
        assert!(!auth.allows(&headers));
        assert!(ApiAuth::default().allows(&HeaderMap::new()));
    }

    #[test]
    fn token_files_are_validated_without_exposing_their_contents() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("api-token");
        std::fs::write(&path, "  a-valid_token.with+padding/=\n").unwrap();
        assert_eq!(
            load_api_token(Some(&path)).unwrap().as_deref(),
            Some("a-valid_token.with+padding/=")
        );
        for invalid in ["\n", "private secret", "private\nsecret", "秘密"] {
            std::fs::write(&path, invalid).unwrap();
            let error = load_api_token(Some(&path)).unwrap_err().to_string();
            assert!(error.contains("API token"));
            assert!(!error.contains("private"));
            assert!(!error.contains("秘密"));
        }
        std::fs::write(&path, "a".repeat(4097)).unwrap();
        assert!(load_api_token(Some(&path)).is_err());
        assert!(load_api_token(Some(&temp.path().join("missing"))).is_err());
        assert!(valid_api_token(&"a".repeat(4096)));
    }

    #[tokio::test]
    async fn unauthenticated_local_monitor_rejects_arbitrary_hostnames() {
        for (host, allowed) in [
            ("localhost:19485", true),
            ("LOCALHOST.", true),
            ("127.0.0.1:19485", true),
            ("[::1]:19485", true),
            ("attacker.example:19485", false),
            ("localhost.attacker.example", false),
            ("192.0.2.1", false),
            ("attacker@localhost", false),
            ("localhost/usage", false),
            ("localhost?query", false),
        ] {
            let response = handle_request(
                Request::builder()
                    .uri("/usage")
                    .header(HOST, host)
                    .body(())
                    .unwrap(),
                Arc::new(RwLock::new(ServerState::default())),
                Instant::now(),
                ApiAuth::default(),
                default_limits(),
                IpAddr::from([127, 0, 0, 1]),
            )
            .await
            .unwrap();
            assert_eq!(
                response.status(),
                if allowed {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                },
                "{host}"
            );
        }
        assert!(!has_local_host(&HeaderMap::new()));
        let mut ambiguous = HeaderMap::new();
        ambiguous.append(HOST, "localhost".parse().unwrap());
        ambiguous.append(HOST, "attacker.example".parse().unwrap());
        assert!(!has_local_host(&ambiguous));
    }

    #[tokio::test]
    async fn authentication_guards_every_route_before_accessing_data() {
        let auth = ApiAuth::for_bind("127.0.0.1".parse().unwrap(), Some("secret-token")).unwrap();
        let state = Arc::new(RwLock::new(ServerState {
            errors: vec!["private-provider-detail".into()],
            ..ServerState::default()
        }));
        for path in [
            "/events",
            "/api/v1/events",
            "/api/v1/usage/codex",
            "/api/v1/status/claude",
            "/api/v1/history/codex?account=private",
            "/history",
            "/",
            "/usage",
            "/accounts",
            "/history",
            "/history/claude",
            "/api/v1/history/codex?account=Work",
            "/budget",
            "/cost",
            "/session",
            "/health",
            "/new-route",
        ] {
            let response = handle_request(
                Request::builder().uri(path).body(()).unwrap(),
                Arc::clone(&state),
                Instant::now(),
                auth,
                default_limits(),
                IpAddr::from([127, 0, 0, 1]),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(
                response.headers()[WWW_AUTHENTICATE],
                "Bearer realm=\"caut\""
            );
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body,
                serde_json::json!({ "error": "Authentication required" })
            );
        }
        let response = handle_request(
            Request::builder()
                .uri("/health")
                .header(AUTHORIZATION, "Bearer secret-token")
                .body(())
                .unwrap(),
            state,
            Instant::now(),
            auth,
            default_limits(),
            IpAddr::from([127, 0, 0, 1]),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    }

    #[test]
    fn health_distinguishes_startup_success_and_failure() {
        let start = std::time::Instant::now();
        let mut state = ServerState::default();
        assert_eq!(health_response(&state, start).status, "starting");
        state.last_refresh = Some(chrono::Utc::now());
        assert_eq!(health_response(&state, start).status, "ok");
        state.errors.push("provider unavailable".into());
        assert_eq!(health_response(&state, start).status, "degraded");
    }

    #[tokio::test]
    async fn rate_limiting_precedes_auth_routing_and_ignores_forwarded_headers() {
        let auth = ApiAuth::for_bind("127.0.0.1".parse().unwrap(), Some("secret-token")).unwrap();
        let state = Arc::new(RwLock::new(ServerState::default()));
        let limits = Arc::new(Mutex::new(
            ApiRateLimiter::new(&ApiRateLimitConfig {
                requests_per_minute: 1,
                burst: 1,
                ..ApiRateLimitConfig::default()
            })
            .unwrap(),
        ));
        let peer = IpAddr::from([192, 0, 2, 1]);
        let first = handle_request(
            Request::builder().uri("/health").body(()).unwrap(),
            Arc::clone(&state),
            Instant::now(),
            auth,
            Arc::clone(&limits),
            peer,
        )
        .await
        .unwrap();
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);

        // No throttled request may reach the data lock, even with valid auth.
        let guard = state.write().await;
        for (index, path) in [
            "/usage",
            "/accounts",
            "/budget",
            "/cost",
            "/session",
            "/health",
            "/unknown",
        ]
        .into_iter()
        .enumerate()
        {
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                handle_request(
                    Request::builder()
                        .uri(path)
                        .header(AUTHORIZATION, "Bearer secret-token")
                        .header("X-Forwarded-For", format!("203.0.113.{index}"))
                        .header("Forwarded", format!("for=203.0.113.{index}"))
                        .body(())
                        .unwrap(),
                    Arc::clone(&state),
                    Instant::now(),
                    auth,
                    Arc::clone(&limits),
                    peer,
                ),
            )
            .await
            .expect("rate limit before data access")
            .unwrap();
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
            let retry: u64 = response.headers()[RETRY_AFTER]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!((1..=60).contains(&retry));
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["error"], "Rate limit exceeded");
            assert_eq!(value["retryAfterSeconds"], retry);
        }
        drop(guard);
        let independent = handle_request(
            Request::builder()
                .uri("/health")
                .header(AUTHORIZATION, "Bearer secret-token")
                .body(())
                .unwrap(),
            state,
            Instant::now(),
            auth,
            limits,
            IpAddr::from([192, 0, 2, 2]),
        )
        .await
        .unwrap();
        assert_eq!(independent.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn reconnecting_http_clients_share_the_transport_peer_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let registration =
            Registration::publish(Some(&temp.path().join("server.json")), addr).unwrap();
        let limits = Arc::new(Mutex::new(
            ApiRateLimiter::new(&ApiRateLimitConfig {
                requests_per_minute: 1,
                burst: 1,
                ..ApiRateLimitConfig::default()
            })
            .unwrap(),
        ));
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            accept_loop(
                listener,
                Arc::new(RwLock::new(ServerState::default())),
                Instant::now(),
                &registration,
                ApiAuth::default(),
                limits,
            )
            .await;
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let first = client
            .get(format!("http://{addr}/health"))
            .header("Connection", "close")
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        first.bytes().await.unwrap();
        let second = client
            .get(format!("http://{addr}/usage"))
            .header("Connection", "close")
            .header("X-Forwarded-For", "198.51.100.1")
            .header("Forwarded", "for=198.51.100.2")
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(second.headers().contains_key(RETRY_AFTER));
        let body: serde_json::Value = second.json().await.unwrap();
        assert_eq!(body["error"], "Rate limit exceeded");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn zero_interval_is_a_configuration_error() {
        let args = ServeArgs::parse_from(["serve", "--interval", "0"]);
        assert!(matches!(execute(&args).await, Err(CautError::Config(_))));
    }

    #[tokio::test]
    async fn server_discovery_records_the_assigned_port() {
        let temp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut args = ServeArgs::parse_from(["serve", "--port", "0"]);
        args.pid_file = Some(temp.path().join("server.json"));
        let _registration = Registration::publish(args.pid_file.as_deref(), addr).unwrap();
        let info: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(args.pid_file.unwrap()).unwrap())
                .unwrap();
        assert_ne!(addr.port(), 0);
        assert_eq!(info["port"].as_u64(), Some(u64::from(addr.port())));
    }

    #[tokio::test]
    async fn health_responds_before_provider_fetch_completes() {
        let response = handle_request(
            Request::builder()
                .uri("/health")
                .header(HOST, "localhost")
                .body(())
                .unwrap(),
            Arc::new(RwLock::new(ServerState::default())),
            std::time::Instant::now(),
            ApiAuth::default(),
            default_limits(),
            IpAddr::from([127, 0, 0, 1]),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "starting");
        assert_eq!(body["credentialWatches"], 0);
    }

    fn observation(provider: Provider, at: chrono::DateTime<chrono::Utc>) -> ProviderPayload {
        ProviderPayload {
            provider: provider.cli_name().to_string(),
            observation_scope: None,
            selected_account_id: None,
            account: Some("observed-account".to_string()),
            version: None,
            source: "api".to_string(),
            cache: None,
            forecasts: None,
            status: None,
            usage: crate::core::models::UsageSnapshot {
                updated_at: at,
                primary: Some(crate::core::models::RateWindow {
                    used_percent: 40.0,
                    window_minutes: Some(300),
                    resets_at: None,
                    reset_description: None,
                }),
                ..crate::core::models::UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        }
    }

    fn fetch_report(
        outcomes: Vec<crate::cli::usage::ProviderFetchResult>,
        payloads: Vec<ProviderPayload>,
    ) -> UsageFetchReport {
        UsageFetchReport {
            results: crate::cli::usage::UsageResults {
                payloads,
                errors: outcomes
                    .iter()
                    .filter_map(|outcome| {
                        outcome
                            .error
                            .as_ref()
                            .map(|error| format!("{}: {error}", outcome.provider.cli_name()))
                    })
                    .collect(),
            },
            outcomes,
        }
    }

    fn successful_refresh(
        provider: Provider,
        account: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> UsageFetchReport {
        let mut payload = observation(provider, at);
        payload.account = Some(account.to_string());
        fetch_report(
            vec![crate::cli::usage::ProviderFetchResult {
                provider,
                snapshot_id: Some(1),
                error: None,
            }],
            vec![payload],
        )
    }

    fn scoped_observation(scope: &str, at: chrono::DateTime<chrono::Utc>) -> ProviderPayload {
        let mut payload = observation(Provider::Zai, at);
        // Equal display labels must not merge distinct credential scopes.
        payload.observation_scope = Some(scope.to_string());
        payload.selected_account_id = Some(scope.to_string());
        payload
    }

    #[test]
    fn history_degradation_is_visible_without_opening_provider_circuits() {
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut state = ServerState {
            providers: vec![Provider::Codex],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        let storage_error = "codex [work]: history observation was not saved: database is locked";
        for _ in 0..4 {
            let mut report = successful_refresh(Provider::Codex, "work", wall);
            report.outcomes[0].snapshot_id = None;
            report.results.errors.push(storage_error.into());
            assert!(apply_fetch_report(
                &mut state,
                &mut circuits,
                &[Provider::Codex],
                Ok(report),
                now,
                wall,
            ));
            assert_eq!(state.errors, vec![storage_error.to_string()]);
            assert_eq!(health_response(&state, now).status, "degraded");
            assert_eq!(
                state.circuits[0].state,
                crate::storage::CircuitState::Closed
            );
            assert_eq!(state.payloads.len(), 1);
            assert!(state.payloads[0].cache.is_none());
        }
        assert!(apply_fetch_report(
            &mut state,
            &mut circuits,
            &[Provider::Codex],
            Ok(successful_refresh(Provider::Codex, "work", wall)),
            now,
            wall,
        ));
        assert_eq!(state.errors, Vec::<String>::new());
        assert_eq!(health_response(&state, now).status, "ok");
        assert!(state.payloads[0].cache.is_none());
    }

    #[test]
    fn partial_account_refresh_retains_failed_sibling_without_disk_cache() {
        use crate::cli::usage::ProviderFetchResult;

        let now = Instant::now();
        let wall = chrono::Utc::now();
        let observed = wall - chrono::Duration::hours(2);
        let mut failed = scoped_observation("failed", observed);
        failed.forecasts = crate::core::prediction::forecast_payload(&failed, None, &[], observed);
        assert!(failed.forecasts.is_some());
        let mut state = ServerState {
            providers: vec![Provider::Zai, Provider::Claude],
            payloads: vec![
                scoped_observation("working", observed),
                failed,
                observation(Provider::Claude, wall),
            ],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        let report = fetch_report(
            vec![
                ProviderFetchResult {
                    provider: Provider::Zai,
                    snapshot_id: Some(1),
                    error: None,
                },
                ProviderFetchResult {
                    provider: Provider::Zai,
                    snapshot_id: None,
                    error: Some(CautError::RateLimited {
                        provider: "zai".into(),
                        retry_after: Some(Duration::from_secs(240)),
                        message: "retry later".into(),
                    }),
                },
            ],
            vec![scoped_observation("working", wall)],
        );
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[Provider::Zai],
            Ok(report),
            now,
            wall,
        );

        assert_eq!(state.payloads.len(), 3);
        let retained = state
            .payloads
            .iter()
            .find(|row| row.observation_scope.as_deref() == Some("failed"))
            .unwrap();
        assert_eq!(retained.usage.updated_at, observed);
        assert!(retained.forecasts.is_none());
        let cache = retained.cache.as_ref().unwrap();
        assert_eq!(cache.cached_at, observed);
        assert_eq!(cache.age_seconds, 7200);
        assert!(cache.stale);
        assert_eq!(cache.reason, "fallback");
        assert!(
            cache
                .fetch_error
                .as_deref()
                .unwrap()
                .contains("Incomplete account refresh")
        );
        for live in state
            .payloads
            .iter()
            .filter(|row| row.observation_scope.as_deref() != Some("failed"))
        {
            assert_eq!(live.usage.updated_at, wall);
            assert!(live.cache.is_none());
        }
        assert_eq!(state.errors.len(), 1);
        assert_eq!(health_response(&state, now).status, "degraded");
        assert!(!circuits.get_mut(&Provider::Zai).unwrap().try_acquire(now));
    }

    #[test]
    fn account_recovery_replaces_fallback_once_and_drops_unreported_accounts() {
        use crate::cli::usage::ProviderFetchResult;

        let now = Instant::now();
        let wall = chrono::Utc::now();
        let observed = wall - chrono::Duration::minutes(2);
        let mut failed = scoped_observation("recovered", observed);
        mark_cached(&mut failed, "previous failure", wall);
        let mut state = ServerState {
            payloads: vec![failed, scoped_observation("no-longer-reported", observed)],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        for _ in 0..2 {
            let report = fetch_report(
                vec![ProviderFetchResult {
                    provider: Provider::Zai,
                    snapshot_id: Some(1),
                    error: None,
                }],
                vec![scoped_observation("recovered", wall)],
            );
            apply_fetch_report(
                &mut state,
                &mut circuits,
                &[Provider::Zai],
                Ok(report),
                now,
                wall,
            );
            assert_eq!(state.payloads.len(), 1);
            assert_eq!(
                state.payloads[0].observation_scope.as_deref(),
                Some("recovered")
            );
            assert_eq!(state.payloads[0].usage.updated_at, wall);
            assert!(state.payloads[0].cache.is_none());
            assert_eq!(state.errors, Vec::<String>::new());
        }
    }

    #[test]
    fn partial_refresh_never_retains_an_unverified_native_login_as_a_sibling() {
        use crate::cli::usage::ProviderFetchResult;

        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut state = ServerState {
            payloads: vec![observation(Provider::Zai, wall)],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        let report = fetch_report(
            vec![
                ProviderFetchResult {
                    provider: Provider::Zai,
                    snapshot_id: Some(1),
                    error: None,
                },
                ProviderFetchResult {
                    provider: Provider::Zai,
                    snapshot_id: None,
                    error: Some(CautError::Timeout(30)),
                },
            ],
            vec![scoped_observation("current", wall)],
        );
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[Provider::Zai],
            Ok(report),
            now,
            wall,
        );
        assert_eq!(state.payloads.len(), 1);
        assert_eq!(
            state.payloads[0].observation_scope.as_deref(),
            Some("current")
        );
        assert!(state.payloads[0].cache.is_none());
    }

    #[test]
    fn fallback_never_revives_an_observation_already_marked_stale() {
        let wall = chrono::Utc::now();
        let observed = wall + chrono::Duration::seconds(10);
        let mut state = ServerState {
            payloads: vec![observation(Provider::Zai, observed)],
            provider_errors: HashMap::from([(Provider::Zai, "zai: unavailable".into())]),
            ..ServerState::default()
        };
        for checked_at in [wall, observed + chrono::Duration::seconds(1)] {
            update_polling_state(&mut state, &HashMap::new(), Instant::now(), checked_at);
            let cache = state.payloads[0].cache.as_ref().unwrap();
            assert_eq!(cache.cached_at, observed);
            assert!(cache.stale);
        }
    }

    async fn next_admitted_refresh(
        refreshes: &mut ProviderRefreshes<UsageFetchReport>,
    ) -> (Provider, UsageFetchReport) {
        loop {
            let completed = tokio::time::timeout(Duration::from_secs(1), refreshes.pending.next())
                .await
                .expect("a ready provider must not wait for a blocked peer")
                .expect("a refresh is pending");
            let provider = completed.provider;
            if let Some(report) = refreshes.finish(completed) {
                return (provider, report);
            }
        }
    }

    #[test]
    fn account_failures_preserve_live_peers_and_longest_cooldown() {
        use crate::cli::usage::ProviderFetchResult;

        for failure_first in [true, false] {
            for rate_limited in [true, false] {
                let now = Instant::now();
                let wall = chrono::Utc::now();
                let mut state = ServerState::default();
                let mut circuits = HashMap::new();
                let mut report = successful_refresh(Provider::Zai, "working", wall);
                let error = if rate_limited {
                    CautError::RateLimited {
                        provider: "zai".into(),
                        retry_after: Some(Duration::from_secs(240)),
                        message: "quota".into(),
                    }
                } else {
                    CautError::AuthInvalid {
                        provider: "zai".into(),
                        reason: "expired".into(),
                    }
                };
                report.outcomes.insert(
                    usize::from(!failure_first),
                    ProviderFetchResult {
                        provider: Provider::Zai,
                        snapshot_id: None,
                        error: Some(error),
                    },
                );
                report
                    .results
                    .errors
                    .push("zai [broken]: request failed".into());
                if rate_limited {
                    report.outcomes.push(ProviderFetchResult {
                        provider: Provider::Zai,
                        snapshot_id: None,
                        error: Some(CautError::RateLimited {
                            provider: "zai".into(),
                            retry_after: Some(Duration::from_secs(30)),
                            message: "shorter cooldown".into(),
                        }),
                    });
                }
                apply_fetch_report(
                    &mut state,
                    &mut circuits,
                    &[Provider::Zai],
                    Ok(report),
                    now,
                    wall,
                );
                assert_eq!(state.payloads.len(), 1);
                assert!(state.payloads[0].cache.is_none());
                assert_eq!(state.errors, ["zai [broken]: request failed"]);
                assert_eq!(
                    circuits
                        .get_mut(&Provider::Zai)
                        .unwrap()
                        .try_acquire(now + Duration::from_secs(120)),
                    !rate_limited
                );
                assert!(
                    circuits
                        .get_mut(&Provider::Zai)
                        .unwrap()
                        .try_acquire(now + Duration::from_secs(241))
                );
            }
        }
    }

    #[tokio::test]
    async fn fast_provider_publishes_while_another_request_is_blocked() {
        let now = chrono::Utc::now();
        let observed = now - chrono::Duration::hours(2);
        let mut state = ServerState {
            payloads: vec![observation(Provider::Codex, observed)],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let (slow, waiting) = tokio::sync::oneshot::channel();
        refreshes.start(Provider::Codex, async move { waiting.await.unwrap() });
        refreshes.start(
            Provider::Claude,
            std::future::ready(successful_refresh(Provider::Claude, "fast", now)),
        );

        let (provider, report) = next_admitted_refresh(&mut refreshes).await;
        assert_eq!(provider, Provider::Claude);
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[provider],
            Ok(report),
            Instant::now(),
            now,
        );
        assert!(refreshes.running.contains_key(&Provider::Codex));
        assert!(!slow.is_closed());
        assert_eq!(
            state
                .payloads
                .iter()
                .find(|payload| payload.provider == "codex")
                .unwrap()
                .usage
                .updated_at,
            observed
        );
        assert_eq!(
            state
                .payloads
                .iter()
                .find(|payload| payload.provider == "claude")
                .unwrap()
                .account
                .as_deref(),
            Some("fast")
        );

        slow.send(successful_refresh(Provider::Codex, "eventually-ready", now))
            .unwrap();
        let (provider, report) = next_admitted_refresh(&mut refreshes).await;
        assert_eq!(provider, Provider::Codex);
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[provider],
            Ok(report),
            Instant::now(),
            now,
        );
        assert_eq!(state.payloads.len(), 2);
        assert!(
            state
                .payloads
                .iter()
                .all(|payload| payload.usage.updated_at == now)
        );
    }

    #[tokio::test]
    async fn credential_change_cancels_only_the_changed_inflight_provider() {
        let now = chrono::Utc::now();
        let mut state = ServerState {
            payloads: vec![
                observation(Provider::Codex, now),
                observation(Provider::Claude, now),
            ],
            ..ServerState::default()
        };
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let (old_login, old_response) = tokio::sync::oneshot::channel();
        let (other_login, other_response) = tokio::sync::oneshot::channel();
        refreshes.start(Provider::Codex, async move { old_response.await.unwrap() });
        refreshes.start(
            Provider::Claude,
            async move { other_response.await.unwrap() },
        );
        assert!(futures::poll!(refreshes.pending.next()).is_pending());

        let changes = credential_events([WatchEvent::AccountSwitch {
            provider: Provider::Codex,
            identity: crate::core::credential_hash::IdentityFields::default(),
            path: "codex.json".into(),
        }]);
        refreshes.invalidate(Provider::Codex);
        invalidate_credentials(&mut state, &mut circuits, &changes, Instant::now(), now);
        refreshes.start(
            Provider::Codex,
            std::future::ready(successful_refresh(Provider::Codex, "new-login", now)),
        );
        let (provider, report) = next_admitted_refresh(&mut refreshes).await;
        assert_eq!(provider, Provider::Codex);
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[provider],
            Ok(report),
            Instant::now(),
            now,
        );
        // Poll any canceled completion; the unaffected provider is still pending.
        while let std::task::Poll::Ready(Some(completed)) = futures::poll!(refreshes.pending.next())
        {
            assert!(refreshes.finish(completed).is_none());
        }
        assert!(old_login.is_closed());
        assert!(!other_login.is_closed());
        assert!(refreshes.running.contains_key(&Provider::Claude));
        assert_eq!(
            state
                .payloads
                .iter()
                .find(|payload| payload.provider == "codex")
                .unwrap()
                .account
                .as_deref(),
            Some("new-login")
        );
        assert_eq!(
            state
                .payloads
                .iter()
                .find(|payload| payload.provider == "claude")
                .unwrap()
                .account
                .as_deref(),
            Some("observed-account")
        );

        other_login
            .send(successful_refresh(
                Provider::Claude,
                "unaffected-login",
                now,
            ))
            .unwrap();
        let (provider, report) = next_admitted_refresh(&mut refreshes).await;
        assert_eq!(provider, Provider::Claude);
        apply_fetch_report(
            &mut state,
            &mut circuits,
            &[provider],
            Ok(report),
            Instant::now(),
            now,
        );
        assert_eq!(state.payloads.len(), 2);
    }

    #[tokio::test]
    async fn completed_old_generation_never_runs_its_persistence_step() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let writes = Arc::new(AtomicUsize::new(0));
        let mut refreshes = ProviderRefreshes::<Box<dyn FnOnce() + Send>>::new();
        let old_writes = Arc::clone(&writes);
        refreshes.start(
            Provider::Codex,
            std::future::ready(Box::new(move || {
                old_writes.store(1, Ordering::SeqCst);
            }) as Box<dyn FnOnce() + Send>),
        );
        let completed = refreshes.pending.next().await.unwrap();
        // The response has arrived, but a login change is queued before commit.
        refreshes.invalidate(Provider::Codex);
        assert!(refreshes.finish(completed).is_none());
        assert_eq!(writes.load(Ordering::SeqCst), 0);

        let current_writes = Arc::clone(&writes);
        refreshes.start(
            Provider::Codex,
            std::future::ready(Box::new(move || {
                current_writes.store(2, Ordering::SeqCst);
            }) as Box<dyn FnOnce() + Send>),
        );
        let completed = refreshes.pending.next().await.unwrap();
        refreshes.finish(completed).unwrap()();
        assert_eq!(writes.load(Ordering::SeqCst), 2);
    }

    async fn saved_account_rate_limit_fixture(config: &std::path::Path) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .respond_with(wiremock::ResponseTemplate::new(429).insert_header("Retry-After", "180"))
            .expect(1)
            .mount(&server)
            .await;
        std::fs::write(
            config,
            format!("[providers.zai]\napi_base = {:?}\n", server.uri()),
        )
        .unwrap();
        server
    }

    #[tokio::test]
    async fn saved_account_change_cannot_overtake_a_queued_rate_limit() {
        use crate::storage::{TokenAccount, TokenAccountStore};

        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let _config = CostEnvVar::set("CAUT_CONFIG", &config);
        let _config_dir = CostEnvVar::set("CAUT_CONFIG_DIR", directory.path());
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _data = CostEnvVar::set("CAUT_DATA_DIR", directory.path().join("data"));
        let server = saved_account_rate_limit_fixture(&config).await;
        let registry = AppPaths::new().token_accounts_file();
        TokenAccountStore::update(&registry, |store| {
            store.add(Provider::Zai, TokenAccount::new("first", "first-key"))
        })
        .unwrap();
        let args = crate::cli::args::UsageArgs::parse_from([
            "usage",
            "--provider",
            "zai",
            "--all-accounts",
            "--source",
            "api",
        ]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            None,
            None,
        )
        .await;
        let completed = tokio::time::timeout(Duration::from_secs(5), refreshes.pending.next())
            .await
            .unwrap()
            .unwrap();
        let mut ready = VecDeque::new();
        enqueue_refresh_completion(completed, &mut refreshes, &mut ready);
        assert_eq!(refreshes.pending_rate_limits.len(), 1);

        // Keep the completed response queued, just as when durable alert
        // admission is busy. A registry event must retire its generation now,
        // but it cannot admit either the old account or the newly added one.
        TokenAccountStore::update(&registry, |store| {
            store.add(Provider::Zai, TokenAccount::new("second", "second-key"))
        })
        .unwrap();
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            Some(&HashMap::new()),
            None,
        )
        .await;
        assert!(refreshes.running.is_empty());
        assert!(refreshes.pending.is_empty());
        let mut changes = HashMap::new();
        {
            let mut state = state.write().await;
            assert!(!finish_refresh(
                ready.pop_front().unwrap(),
                &args,
                &mut state,
                &mut circuits,
                &mut refreshes,
                &mut changes,
            ));
        }
        assert!(refreshes.pending_rate_limits.is_empty());
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            Some(&changes),
            None,
        )
        .await;
        assert!(refreshes.running.is_empty());
        assert!(refreshes.pending.is_empty());
        let state = state.read().await;
        assert!(state.payloads.is_empty());
        assert_eq!(state.circuits[0].consecutive_failures, 1);
        assert_eq!(state.circuits[0].state, crate::storage::CircuitState::Open);
        assert!(state.circuits[0].retry_after_seconds.unwrap() > 170);
        drop(state);
        server.verify().await;
    }

    #[tokio::test]
    async fn reloading_monitored_providers_moves_native_switch_detection() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let _config = CostEnvVar::set("CAUT_CONFIG", &config);
        let _providers = CostEnvVar::set("CAUT_PROVIDERS", "codex,claude");
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _claude = CostEnvVar::set("CLAUDE_CONFIG_DIR", directory.path().join("claude"));
        let _codex = CostEnvVar::set("CODEX_HOME", directory.path());
        let auth = directory.path().join("auth.json");
        std::fs::write(&auth, r#"{"tokens":{"account_id":"first"}}"#).unwrap();
        let args = crate::cli::args::UsageArgs::parse_from(["usage", "--offline"]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let mut watcher = CredentialWatcher::new().unwrap();

        for (disabled, enabled) in [
            (Provider::Codex, Provider::Claude),
            (Provider::Claude, Provider::Codex),
        ] {
            std::fs::write(
                &config,
                format!("[providers.{}]\nenabled = false\n", disabled.cli_name()),
            )
            .unwrap();
            schedule_refreshes(
                &args,
                &state,
                &mut circuits,
                &mut refreshes,
                Some(&mut watcher),
                None,
                None,
            )
            .await;
            assert_eq!(state.read().await.credential_watches, 1);
            assert!(watcher.is_watching(enabled));
            assert!(!watcher.is_watching(disabled));
        }

        std::fs::write(auth, r#"{"tokens":{"account_id":"second"}}"#).unwrap();
        assert!(matches!(
            watcher.recv_timeout(Duration::from_secs(8)).unwrap(),
            WatchEvent::AccountSwitch {
                provider: Provider::Codex,
                ..
            }
        ));
    }

    fn write_saved_claude_login(home: &std::path::Path, token: &str) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(
            home.join(".credentials.json"),
            serde_json::json!({"claudeAiOauth": {"accessToken": token}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({"oauthAccount": {
                "accountUuid": "saved-user", "organizationUuid": "saved-org"
            }})
            .to_string(),
        )
        .unwrap();
    }

    async fn await_saved_source_change(watcher: &mut SavedAccountWatcher) {
        tokio::time::timeout(Duration::from_secs(4), async {
            while !watcher.changed() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the selected native source must remain monitored");
    }

    #[tokio::test]
    async fn saved_source_watches_survive_invalid_configuration_until_native_recovery() {
        use crate::storage::{TokenAccount, TokenAccountStore};

        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let _config = CostEnvVar::set("CAUT_CONFIG", &config);
        let _config_dir = CostEnvVar::set("CAUT_CONFIG_DIR", directory.path());
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _data = CostEnvVar::set("CAUT_DATA_DIR", directory.path().join("data"));
        let home = directory.path().join("native");
        write_saved_claude_login(&home, "sk-ant-oat-first");
        let registry = AppPaths::new().token_accounts_file();
        TokenAccountStore::update(&registry, |store| {
            store.add(
                Provider::Claude,
                TokenAccount::linked_claude("work", &home)?,
            )
        })
        .unwrap();
        std::fs::write(&config, "").unwrap();
        let args = crate::cli::args::UsageArgs::parse_from([
            "usage",
            "--provider",
            "claude",
            "--all-accounts",
            "--offline",
        ]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        let mut watcher = SavedAccountWatcher::new(registry, &[Provider::Claude]);
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            None,
            None,
        )
        .await;
        std::fs::write(&config, "[invalid TOML").unwrap();
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            Some(&HashMap::new()),
            None,
        )
        .await;
        {
            let state = state.read().await;
            assert_eq!(state.providers, []);
            assert!(state.refresh_error.is_some());
            update_saved_account_watches(&mut watcher, &state);
            drop(state);
        }
        assert!(refreshes.running.is_empty());
        std::fs::write(&config, "").unwrap();
        write_saved_claude_login(&home, "sk-ant-oat-renewed");
        await_saved_source_change(&mut watcher).await;
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            None,
            Some(&HashMap::new()),
            None,
        )
        .await;
        assert_eq!(state.read().await.providers, [Provider::Claude]);
        assert!(state.read().await.refresh_error.is_none());
        assert!(refreshes.running.contains_key(&Provider::Claude));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_default_claude_metadata_alias_is_watched_when_retargeted() {
        use crate::storage::{TokenAccount, TokenAccountStore};

        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let user_home = directory.path().join("user");
        let _user_home = CostEnvVar::set("HOME", &user_home);
        let home = user_home.join(".claude");
        write_saved_claude_login(&home, "sk-ant-oat-first");
        let first = directory.path().join("first-account.json");
        let second = directory.path().join("second-account.json");
        std::fs::rename(home.join(".claude.json"), &first).unwrap();
        std::fs::copy(&first, &second).unwrap();
        let alias = user_home.join(".claude.json");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let account = TokenAccount::linked_claude("work", &home).unwrap();
        let profile = account.fetch_context().claude_profile.unwrap();
        let paths = profile.watch_paths();
        assert!(paths.contains(&alias));
        assert!(paths.contains(&first.canonicalize().unwrap()));
        assert!(paths.contains(&home.canonicalize().unwrap().join(".claude.json")));
        let registry = directory.path().join("accounts.json");
        TokenAccountStore::update(&registry, |store| store.add(Provider::Claude, account)).unwrap();
        let mut watcher = SavedAccountWatcher::new(registry, &[Provider::Claude]);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        await_saved_source_change(&mut watcher).await;
        assert!(profile.credential().is_none());

        // A local account file can temporarily shadow the default alias. Both
        // names must stay watched so a later native save cannot hide its change.
        std::fs::copy(&first, home.join(".claude.json")).unwrap();
        assert!(profile.watch_paths().contains(&alias));
    }

    #[tokio::test]
    async fn switch_seen_while_configuration_is_invalid_survives_recovery() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let _config = CostEnvVar::set("CAUT_CONFIG", &config);
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _codex = CostEnvVar::set("CODEX_HOME", directory.path());
        let auth = directory.path().join("auth.json");
        std::fs::write(&auth, r#"{"tokens":{"account_id":"first"}}"#).unwrap();
        std::fs::write(&config, "").unwrap();
        let args =
            crate::cli::args::UsageArgs::parse_from(["usage", "--provider", "codex", "--offline"]);
        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let mut refreshes = ProviderRefreshes::new();
        // Some installations start up monitoring only API-based providers.
        let mut watcher = watch_credentials(&[Provider::Zai]).unwrap();
        assert_eq!(watcher.watch_count(), 0);
        let (request, _receiver) = manual_request(Provider::Codex);
        assert_eq!(
            request_refresh(
                &request,
                &args,
                &state,
                &mut circuits,
                &mut refreshes,
                Some(&mut watcher)
            )
            .await,
            refresh::Admission::Scheduled
        );

        std::fs::write(&config, "[invalid TOML").unwrap();
        assert_eq!(
            request_refresh(
                &request,
                &args,
                &state,
                &mut circuits,
                &mut refreshes,
                Some(&mut watcher)
            )
            .await,
            refresh::Admission::NotMonitored
        );
        assert!(refreshes.running.is_empty());
        assert_eq!(state.read().await.credential_watches, 1);
        std::fs::write(&auth, r#"{"tokens":{"account_id":"second"}}"#).unwrap();

        let changes = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let changes = pending_credential_changes(Some(&watcher), false);
                if !changes.is_empty() {
                    break changes;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(changes[&Provider::Codex], CredentialChange::Switch);
        {
            let mut state = state.write().await;
            invalidate_refreshes(&mut state, &mut circuits, &mut refreshes, &changes);
        }
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            Some(&mut watcher),
            Some(&changes),
            None,
        )
        .await;
        assert!(refreshes.running.is_empty());
        std::fs::write(config, "").unwrap();
        schedule_refreshes(
            &args,
            &state,
            &mut circuits,
            &mut refreshes,
            Some(&mut watcher),
            None,
            None,
        )
        .await;
        assert!(refreshes.running.contains_key(&Provider::Codex));
        assert_eq!(
            refreshes.capture_trigger(Provider::Codex),
            SnapshotTrigger::Switch
        );
    }

    #[tokio::test]
    async fn hot_policy_change_rejects_completed_refresh_before_commit() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let _config = CostEnvVar::set("CAUT_CONFIG", &config);
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path().join("cache"));
        let _home = CostEnvVar::set("CODEX_HOME", directory.path().join("codex"));
        let _access = CostEnvVar::set("CODEX_ACCESS_TOKEN", "");
        let _api_key = CostEnvVar::set("CODEX_API_KEY", "");
        let args = crate::cli::args::UsageArgs::parse_from([
            "usage",
            "--provider",
            "codex",
            "--source",
            "oauth",
            "--offline",
        ]);
        for replacement in ["[providers.codex]\nstrategies = ['web']\n", "[invalid TOML"] {
            std::fs::write(&config, "[providers.codex]\nstrategies = ['oauth']\n").unwrap();
            let selected = monitored_selection(&args).unwrap();
            let pending = fetch_monitored_usage(&args, SnapshotTrigger::Periodic, Provider::Codex)
                .await
                .unwrap();
            let mut refreshes = ProviderRefreshes::new();
            refreshes.start(Provider::Codex, std::future::ready(Ok(pending)));
            let completed = refreshes.pending.next().await.unwrap();
            assert!(completion_matches_selection(&completed, &Ok(selected)));
            let observed = chrono::Utc::now() - chrono::Duration::hours(2);
            let mut state = ServerState {
                providers: vec![Provider::Codex],
                selection_scopes: monitored_selection(&args).unwrap().scopes,
                payloads: vec![observation(Provider::Codex, observed)],
                last_refresh: Some(observed),
                refresh_count: 3,
                ..ServerState::default()
            };
            // The response is ready, but the selected policy changes before
            // the owning loop reaches the synchronous persistence boundary.
            std::fs::write(&config, replacement).unwrap();
            let mut changes = HashMap::new();
            assert!(!finish_refresh(
                completed,
                &args,
                &mut state,
                &mut HashMap::new(),
                &mut refreshes,
                &mut changes,
            ));
            assert!(state.payloads.is_empty());
            assert_eq!(state.refresh_count, 3);
            assert_eq!(state.last_refresh, Some(observed));
            assert!(state.last_credential_change.is_none());
            assert!(changes.contains_key(&Provider::Codex));
            assert!(!refreshes.running.contains_key(&Provider::Codex));
        }
    }

    #[tokio::test]
    async fn policy_change_cancels_only_affected_refresh_and_preserves_cooldown() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path());
        let observed = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut state = ServerState {
            providers: vec![Provider::Codex, Provider::Claude],
            selection_scopes: HashMap::from([
                (Provider::Codex, vec!["old-policy".into()]),
                (Provider::Claude, vec!["unchanged".into()]),
            ]),
            payloads: vec![
                observation(Provider::Codex, observed),
                observation(Provider::Claude, observed),
            ],
            last_refresh: Some(observed),
            last_credential_change: Some(observed),
            ..ServerState::default()
        };
        let mut refreshes = ProviderRefreshes::new();
        let (retired, retired_response) = tokio::sync::oneshot::channel::<()>();
        let (peer, peer_response) = tokio::sync::oneshot::channel::<()>();
        refreshes.start(
            Provider::Codex,
            async move { retired_response.await.unwrap() },
        );
        refreshes.start(
            Provider::Claude,
            async move { peer_response.await.unwrap() },
        );
        assert!(futures::poll!(refreshes.pending.next()).is_pending());
        let now = Instant::now();
        let mut circuits = HashMap::from([(Provider::Codex, CircuitBreaker::default())]);
        circuits.get_mut(&Provider::Codex).unwrap().record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(600)),
                message: "wait before retrying".into(),
            },
            now,
            chrono::Utc::now(),
        );
        let selection = MonitoredSelection {
            providers: vec![Provider::Claude, Provider::Codex],
            scopes: HashMap::from([
                (Provider::Codex, vec!["new-policy".into()]),
                (Provider::Claude, vec!["unchanged".into()]),
            ]),
        };
        assert_eq!(
            reconcile_selection(&mut state, &mut circuits, &mut refreshes, selection, None),
            [Provider::Codex]
        );
        let canceled = refreshes.pending.next().await.unwrap();
        assert!(refreshes.finish(canceled).is_none());
        assert!(retired.is_closed());
        assert!(!peer.is_closed());
        assert!(refreshes.running.contains_key(&Provider::Claude));
        assert_eq!(state.providers, [Provider::Claude, Provider::Codex]);
        assert_eq!(state.payloads.len(), 1);
        assert_eq!(state.payloads[0].provider, "claude");
        assert_eq!(
            state.payloads[0].account.as_deref(),
            Some("observed-account")
        );
        assert_eq!(state.payloads[0].usage.updated_at, observed);
        assert_eq!(state.last_refresh, Some(observed));
        assert_eq!(state.last_credential_change, Some(observed));
        assert!(
            !circuits
                .get_mut(&Provider::Codex)
                .unwrap()
                .try_acquire(now + Duration::from_secs(30))
        );
    }

    #[tokio::test]
    async fn verified_renewal_keeps_its_completed_generation() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path());
        let mut state = ServerState {
            providers: vec![Provider::Codex],
            selection_scopes: HashMap::from([(Provider::Codex, vec!["old-credential".into()])]),
            payloads: vec![observation(Provider::Codex, chrono::Utc::now())],
            ..ServerState::default()
        };
        let mut refreshes = ProviderRefreshes::new();
        refreshes.start(
            Provider::Codex,
            std::future::ready("verified renewed observation"),
        );
        let completed = refreshes.pending.next().await.unwrap();
        reconcile_selection(
            &mut state,
            &mut HashMap::new(),
            &mut refreshes,
            MonitoredSelection {
                providers: vec![Provider::Codex],
                scopes: HashMap::from([(Provider::Codex, vec!["renewed-credential".into()])]),
            },
            Some(Provider::Codex),
        );
        assert!(state.payloads.is_empty());
        assert_eq!(
            refreshes.finish(completed),
            Some("verified renewed observation")
        );
    }

    #[test]
    fn retired_provider_cooldown_remains_private_until_selected_again() {
        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let _cache = CostEnvVar::set("CAUT_CACHE_DIR", directory.path());
        let mut state = ServerState::default();
        let mut refreshes = ProviderRefreshes::<()>::new();
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut circuit = CircuitBreaker::default();
        circuit.record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(600)),
                message: "retry later".into(),
            },
            now,
            wall,
        );
        let mut circuits = HashMap::from([(Provider::Codex, circuit)]);
        update_polling_state(&mut state, &circuits, now, wall);
        assert!(state.circuits.is_empty());
        reconcile_selection(
            &mut state,
            &mut circuits,
            &mut refreshes,
            MonitoredSelection {
                providers: vec![Provider::Codex],
                scopes: HashMap::from([(Provider::Codex, vec!["restored-policy".into()])]),
            },
            None,
        );
        update_polling_state(&mut state, &circuits, now, wall);
        assert_eq!(state.circuits.len(), 1);
        assert_eq!(state.circuits[0].state, crate::storage::CircuitState::Open);
        assert!(!circuits.get_mut(&Provider::Codex).unwrap().try_acquire(now));
    }

    #[tokio::test]
    async fn open_circuit_skips_failed_provider_and_retains_marked_observations() {
        use crate::cli::usage::ProviderFetchResult;
        use crate::storage::CircuitState;

        let observed = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut saved = observation(Provider::Codex, observed);
        saved.forecasts = crate::core::prediction::forecast_payload(&saved, None, &[], observed);
        assert!(saved.forecasts.is_some());
        let state = Arc::new(RwLock::new(ServerState {
            payloads: vec![saved],
            ..ServerState::default()
        }));
        let mut circuits = HashMap::new();
        let mut requests = Vec::new();
        for _ in 0..4 {
            poll_providers(
                &[Provider::Codex, Provider::Claude],
                &state,
                &mut circuits,
                |permitted| {
                    requests.push(permitted.clone());
                    let outcomes = permitted
                        .iter()
                        .map(|provider| ProviderFetchResult {
                            provider: *provider,
                            snapshot_id: (*provider != Provider::Codex).then_some(1),
                            error: (*provider == Provider::Codex).then(|| {
                                CautError::ProviderUnavailable {
                                    provider: "codex".into(),
                                    message: "temporarily unavailable".into(),
                                }
                            }),
                        })
                        .collect();
                    std::future::ready(Ok(fetch_report(
                        outcomes,
                        vec![observation(Provider::Claude, chrono::Utc::now())],
                    )))
                },
            )
            .await;
        }
        assert_eq!(requests[3], vec![Provider::Claude]);
        assert_eq!(
            requests
                .iter()
                .filter(|providers| providers.contains(&Provider::Codex))
                .count(),
            3
        );
        let state = state.read().await;
        assert_eq!(state.refresh_count, 4);
        assert_eq!(state.payloads.len(), 2);
        let retained = state
            .payloads
            .iter()
            .find(|payload| payload.provider == "codex")
            .unwrap();
        assert_eq!(retained.usage.updated_at, observed);
        assert_eq!(retained.source, "api");
        assert!(retained.forecasts.is_none());
        let cache = retained.cache.as_ref().unwrap();
        assert_eq!(cache.cached_at, observed);
        assert!(cache.age_seconds >= 7200);
        assert!(cache.stale);
        assert!(cache.fetch_error.as_ref().unwrap().contains("unavailable"));
        let codex = state
            .circuits
            .iter()
            .find(|circuit| circuit.provider == "codex")
            .unwrap();
        assert_eq!(codex.state, CircuitState::Open);
        assert_eq!(codex.consecutive_failures, 3);
        assert!(codex.next_retry_at.is_some());
        let claude = state
            .circuits
            .iter()
            .find(|circuit| circuit.provider == "claude")
            .unwrap();
        assert_eq!(claude.state, CircuitState::Closed);
        assert_eq!(state.errors.len(), 1);
        assert_eq!(health_response(&state, Instant::now()).status, "degraded");
    }

    #[tokio::test]
    async fn cached_fallback_does_not_close_rate_limit_circuit_or_trigger_more_fetches() {
        use crate::cli::usage::ProviderFetchResult;

        let state = Arc::new(RwLock::new(ServerState::default()));
        let mut circuits = HashMap::new();
        let observed = chrono::Utc::now() - chrono::Duration::minutes(5);
        let fallback = observation(Provider::Codex, observed);
        poll_providers(&[Provider::Codex], &state, &mut circuits, |_| {
            std::future::ready(Ok(fetch_report(
                vec![ProviderFetchResult {
                    provider: Provider::Codex,
                    snapshot_id: None,
                    error: Some(CautError::RateLimited {
                        provider: "codex".into(),
                        retry_after: Some(Duration::from_secs(3600)),
                        message: "retry later".into(),
                    }),
                }],
                vec![fallback],
            )))
        })
        .await;
        let mut called = false;
        let refreshed = poll_providers(&[Provider::Codex], &state, &mut circuits, |_| {
            called = true;
            std::future::ready(Ok(fetch_report(Vec::new(), Vec::new())))
        })
        .await;
        assert!(!called);
        assert!(!refreshed);
        let response = handle_request(
            Request::builder()
                .uri("/health")
                .header(HOST, "localhost")
                .body(())
                .unwrap(),
            Arc::clone(&state),
            Instant::now(),
            ApiAuth::default(),
            default_limits(),
            IpAddr::from([127, 0, 0, 1]),
        )
        .await
        .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let health: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(health["status"], "degraded");
        assert_eq!(health["circuits"][0]["state"], "open");
        assert_eq!(health["circuits"][0]["lastFailureKind"], "rateLimited");
        assert_eq!(health["circuits"][0]["consecutiveFailures"], 1);
        assert!(health["circuits"][0]["retryAfterSeconds"].as_u64().unwrap() > 3500);
        let state = state.read().await;
        assert_eq!(state.refresh_count, 1);
        assert_eq!(state.payloads[0].usage.updated_at, observed);
        assert_eq!(
            state.payloads[0].cache.as_ref().unwrap().cached_at,
            observed
        );
    }

    #[test]
    fn credential_events_coalesce_by_provider_with_switch_priority() {
        let changes = credential_events([
            WatchEvent::TokenRefresh {
                provider: Provider::Codex,
                path: "codex.json".into(),
            },
            WatchEvent::AccountSwitch {
                provider: Provider::Codex,
                identity: crate::core::credential_hash::IdentityFields::default(),
                path: "codex.json".into(),
            },
            WatchEvent::TokenRefresh {
                provider: Provider::Codex,
                path: "codex.json".into(),
            },
            WatchEvent::CredentialsRemoved {
                provider: Provider::Gemini,
                path: "gemini.json".into(),
            },
            WatchEvent::Error {
                message: "watch error".into(),
                path: None,
            },
        ]);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[&Provider::Codex], CredentialChange::Switch);
        assert_eq!(changes[&Provider::Gemini], CredentialChange::Removed);
        assert!(!changes.contains_key(&Provider::Claude));
    }

    #[tokio::test]
    async fn deferred_switch_is_consumed_only_by_a_persisted_current_generation() {
        use crate::cli::usage::ProviderFetchResult;

        let mut refreshes = ProviderRefreshes::new();
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let provider = Provider::Codex;
        let mut circuit = CircuitBreaker::default();
        circuit.record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(180)),
                message: "back off".into(),
            },
            now,
            wall,
        );
        refreshes.credentials_changed(provider, CredentialChange::Switch);
        circuit.credentials_changed(now);
        assert!(!circuit.try_acquire(now));
        assert!(circuit.try_acquire(now + Duration::from_secs(181)));

        // A failed live write and a subsequent token refresh leave the switch pending.
        let unsaved = fetch_report(
            vec![ProviderFetchResult {
                provider,
                snapshot_id: None,
                error: None,
            }],
            Vec::new(),
        );
        refreshes.acknowledge_saved_observations(&unsaved);
        refreshes.credentials_changed(provider, CredentialChange::Refresh);
        assert_eq!(refreshes.capture_trigger(provider), SnapshotTrigger::Switch);
        assert_eq!(
            refreshes.capture_trigger(Provider::Claude),
            SnapshotTrigger::Periodic
        );

        // A second login change can arrive after fetching, before publishing.
        refreshes.start(
            provider,
            std::future::ready(successful_refresh(provider, "old", wall)),
        );
        let superseded = refreshes.pending.next().await.unwrap();
        refreshes.credentials_changed(provider, CredentialChange::Switch);
        assert!(refreshes.finish(superseded).is_none());
        assert_eq!(refreshes.capture_trigger(provider), SnapshotTrigger::Switch);
        refreshes.start(
            provider,
            std::future::ready(successful_refresh(provider, "current", wall)),
        );
        let completed = refreshes.pending.next().await.unwrap();
        let report = refreshes.finish(completed).expect("current generation");
        refreshes.acknowledge_saved_observations(&report);
        assert_eq!(
            refreshes.capture_trigger(provider),
            SnapshotTrigger::Periodic
        );

        // Logging out retires the incoming login even if it was never measurable.
        refreshes.credentials_changed(provider, CredentialChange::Switch);
        refreshes.credentials_changed(provider, CredentialChange::Removed);
        assert_eq!(
            refreshes.capture_trigger(provider),
            SnapshotTrigger::Periodic
        );
    }

    #[test]
    fn credential_changes_clear_old_login_data_and_only_reset_affected_circuits() {
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut state = ServerState::default();
        let mut circuits = HashMap::new();
        for provider in [Provider::Codex, Provider::Claude] {
            let error = CautError::AuthExpired {
                provider: provider.cli_name().to_string(),
            };
            let mut circuit = CircuitBreaker::default();
            circuit.record_failure(&error, now, wall);
            circuits.insert(provider, circuit);
            state.provider_errors.insert(provider, error.to_string());
            state.payloads.push(observation(provider, wall));
        }
        let changed = HashMap::from([(Provider::Codex, CredentialChange::Switch)]);
        invalidate_credentials(&mut state, &mut circuits, &changed, now, wall);
        assert!(circuits.get_mut(&Provider::Codex).unwrap().try_acquire(now));
        assert!(
            !circuits
                .get_mut(&Provider::Claude)
                .unwrap()
                .try_acquire(now)
        );
        assert!(!state.provider_errors.contains_key(&Provider::Codex));
        assert!(state.provider_errors.contains_key(&Provider::Claude));
        assert_eq!(state.payloads.len(), 1);
        assert_eq!(state.payloads[0].provider, "claude");

        let error = CautError::RateLimited {
            provider: "codex".into(),
            retry_after: Some(Duration::from_secs(120)),
            message: "throttled".into(),
        };
        circuits
            .get_mut(&Provider::Codex)
            .unwrap()
            .record_failure(&error, now, wall);
        state
            .provider_errors
            .insert(Provider::Codex, error.to_string());
        invalidate_credentials(&mut state, &mut circuits, &changed, now, wall);
        assert!(!circuits.get_mut(&Provider::Codex).unwrap().try_acquire(now));
        assert!(state.provider_errors.contains_key(&Provider::Codex));
        assert_eq!(health_response(&state, now).status, "degraded");
    }

    #[tokio::test]
    async fn preparation_failure_releases_probe_and_marks_retained_data_as_cached() {
        use crate::cli::usage::ProviderFetchResult;

        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut circuit = CircuitBreaker::default();
        circuit.record_failure(
            &CautError::AuthExpired {
                provider: "codex".into(),
            },
            now.checked_sub(Duration::from_secs(61))
                .expect("clock supports the prior cooldown"),
            wall - chrono::Duration::seconds(61),
        );
        let mut circuits = HashMap::from([(Provider::Codex, circuit)]);
        let state = Arc::new(RwLock::new(ServerState {
            payloads: vec![observation(Provider::Codex, wall)],
            ..ServerState::default()
        }));
        poll_providers(&[Provider::Codex], &state, &mut circuits, |_| {
            std::future::ready(Err(CautError::Config("invalid configuration".into())))
        })
        .await;
        {
            let state = state.read().await;
            assert!(state.payloads[0].cache.is_some());
            assert!(state.errors[0].contains("configuration"));
            drop(state);
        }
        let mut retried = false;
        poll_providers(&[Provider::Codex], &state, &mut circuits, |permitted| {
            retried = true;
            assert_eq!(permitted, vec![Provider::Codex]);
            std::future::ready(Ok(fetch_report(
                vec![ProviderFetchResult {
                    provider: Provider::Codex,
                    snapshot_id: Some(1),
                    error: None,
                }],
                vec![observation(Provider::Codex, chrono::Utc::now())],
            )))
        })
        .await;
        assert!(retried);
        let state = state.read().await;
        assert_eq!(state.errors, Vec::<String>::new());
        assert!(state.payloads[0].cache.is_none());
        assert_eq!(health_response(&state, now).status, "ok");
        drop(state);
    }
}
