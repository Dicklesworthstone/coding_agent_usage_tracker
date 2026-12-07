//! Bounded local reports for the HTTP server.
//!
//! Cost, session and period requests share one refresh per report kind. Transcript
//! discovery, parsing and serialization run outside Tokio's async workers.
//! Expired reports may be served briefly while a refresh is running, with
//! explicit age headers; changing the monitored providers retires both reports.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use http_body_util::{BodyExt, Full};
use hyper::header::{AGE, CACHE_CONTROL, RETRY_AFTER};
use hyper::{Response, StatusCode};
use tokio::sync::{RwLock, Semaphore, watch};

use super::{ApiBody, ServerState, json_response};
use crate::core::models::RobotOutput;
use crate::core::provider::Provider;
use crate::core::report::{ReportQuery, ReportRequest};
use crate::error::{CautError, Result};

const DEFAULT_TTL: Duration = Duration::from_secs(30);
const MAX_TTL: Duration = Duration::from_secs(60);
const ERROR_TTL: Duration = Duration::from_secs(2);
const MAX_STALE_AGE: Duration = Duration::from_secs(300);
const COLD_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    Cost,
    Session,
}

impl Kind {
    #[cfg(test)]
    const fn index(self) -> usize {
        match self {
            Self::Cost => 0,
            Self::Session => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReportKey {
    Cost,
    Session,
    Periodic {
        request: ReportRequest,
        // Calendar reports and an inclusive "today" range must not reuse the
        // preceding UTC day's report after a date/week/month boundary.
        date: NaiveDate,
    },
}

impl ReportKey {
    const fn index(&self) -> usize {
        match self {
            Self::Cost => 0,
            Self::Session => 1,
            Self::Periodic { .. } => 2,
        }
    }
}

impl From<Kind> for ReportKey {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Cost => Self::Cost,
            Kind::Session => Self::Session,
        }
    }
}

#[derive(Debug)]
struct Report {
    key: ReportKey,
    completed_at: Instant,
    body: std::result::Result<hyper::body::Bytes, String>,
}

#[derive(Debug, Default)]
struct Slot {
    report: Option<Arc<Report>>,
    running_generation: Option<u64>,
    running_key: Option<ReportKey>,
}

#[derive(Debug, Default)]
struct CacheState {
    providers: Vec<Provider>,
    generation: u64,
    slots: [Slot; 3],
}

impl CacheState {
    fn select(&mut self, providers: Vec<Provider>) -> bool {
        if self.providers == providers {
            return false;
        }
        self.providers = providers;
        self.generation = self.generation.wrapping_add(1);
        for slot in &mut self.slots {
            slot.report = None;
            // An old scan still owns its worker permit. Do not create another
            // for this kind until it finishes, even if clients cancel requests.
        }
        true
    }
}

/// At most three reports are stored and two scans run, regardless of HTTP concurrency.
#[derive(Debug)]
pub(super) struct LocalReports {
    state: Mutex<CacheState>,
    updates: watch::Sender<()>,
    workers: Arc<Semaphore>,
    ttl: Duration,
}

impl Default for LocalReports {
    fn default() -> Self {
        Self::new(DEFAULT_TTL)
    }
}

impl LocalReports {
    pub(super) fn new(refresh_interval: Duration) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            updates: watch::channel(()).0,
            workers: Arc::new(Semaphore::new(2)),
            ttl: refresh_interval.clamp(Duration::from_secs(1), MAX_TTL),
        }
    }

    pub(super) fn select(&self, providers: &[Provider]) {
        let changed = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .select(local_providers(providers));
        if changed {
            self.updates.send_replace(());
        }
    }

    fn lookup_or_start(
        self: &Arc<Self>,
        key: impl Into<ReportKey>,
        providers: &[Provider],
        now: Instant,
        build: impl FnOnce(Vec<Provider>) -> Result<String> + Send + 'static,
    ) -> Option<ReportView> {
        let key = key.into();
        let (view, work, changed) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = state.select(local_providers(providers));
            let generation = state.generation;
            let selected = state.providers.clone();
            let slot = &mut state.slots[key.index()];
            let fresh = slot.report.as_ref().is_some_and(|report| {
                report.key == key
                    && now.saturating_duration_since(report.completed_at)
                        < if report.body.is_ok() {
                            self.ttl
                        } else {
                            ERROR_TTL
                        }
            });
            let work = if fresh || slot.running_generation.is_some() {
                None
            } else {
                Arc::clone(&self.workers)
                    .try_acquire_owned()
                    .ok()
                    .map(|permit| {
                        slot.running_generation = Some(generation);
                        slot.running_key = Some(key.clone());
                        (generation, selected, permit)
                    })
            };
            let view = slot.report.as_ref().and_then(|report| {
                let age = now.saturating_duration_since(report.completed_at);
                (report.key == key && (fresh || (report.body.is_ok() && age <= MAX_STALE_AGE)))
                    .then(|| ReportView {
                        report: Arc::clone(report),
                        age,
                        stale: !fresh,
                        refreshing: slot.running_key.as_ref() == Some(&key),
                        ttl: if report.body.is_ok() {
                            self.ttl
                        } else {
                            ERROR_TTL
                        },
                    })
            });
            drop(state);
            (view, work, changed)
        };
        if changed {
            self.updates.send_replace(());
        }
        if let Some((generation, providers, permit)) = work {
            let cache = Arc::clone(self);
            let (sender, receiver) = tokio::sync::oneshot::channel();
            // Tokio waits for running spawn_blocking tasks during shutdown.
            // A detached, bounded scan lets Ctrl+C finish even when a native
            // transcript is slow to read. SQLite transactions remain atomic.
            let worker = std::thread::Builder::new()
                .name("caut-local-report".into())
                .spawn(move || {
                    // Readers cannot release this permit by cancelling HTTP
                    // requests; the actual scan owns it until completion.
                    let result = build(providers).map(hyper::body::Bytes::from);
                    drop(permit);
                    let _ = sender.send(result);
                });
            match worker {
                Ok(_worker) => {
                    tokio::spawn(async move {
                        let result = receiver.await.map_or_else(
                            |_| Err("Local report worker ended without a result".into()),
                            |result| result.map_err(|error| error.to_string()),
                        );
                        cache.complete(key, generation, result);
                    });
                }
                Err(error) => self.complete(
                    key,
                    generation,
                    Err(format!("Cannot start local report worker: {error}")),
                ),
            }
        }
        view
    }

    fn complete(
        &self,
        key: ReportKey,
        generation: u64,
        body: std::result::Result<hyper::body::Bytes, String>,
    ) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = state.generation == generation;
            let slot = &mut state.slots[key.index()];
            if slot.running_generation == Some(generation)
                && slot.running_key.as_ref() == Some(&key)
            {
                slot.running_generation = None;
                slot.running_key = None;
                if current {
                    slot.report = Some(Arc::new(Report {
                        key,
                        completed_at: Instant::now(),
                        body,
                    }));
                }
            }
            drop(state);
        }
        self.updates.send_replace(());
    }
}

fn local_providers(providers: &[Provider]) -> Vec<Provider> {
    Provider::ALL
        .iter()
        .copied()
        .filter(|provider| provider.supports_cost_scan() && providers.contains(provider))
        .collect()
}

struct ReportView {
    report: Arc<Report>,
    age: Duration,
    ttl: Duration,
    stale: bool,
    refreshing: bool,
}

impl ReportView {
    fn response(&self) -> Response<ApiBody> {
        let mut response = match &self.report.body {
            Ok(body) => Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .header(CACHE_CONTROL, "no-store")
                .body(Full::new(body.clone()).boxed_unsync())
                .expect("valid local report headers"),
            Err(error) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": error }),
            ),
        };
        let headers = response.headers_mut();
        headers.insert(AGE, self.age.as_secs().into());
        headers.insert(
            "x-caut-report-cache",
            hyper::header::HeaderValue::from_static(if self.stale { "stale" } else { "fresh" }),
        );
        headers.insert("x-caut-report-ttl-seconds", self.ttl.as_secs().into());
        if self.refreshing {
            headers.insert(
                "x-caut-report-refresh",
                hyper::header::HeaderValue::from_static("running"),
            );
        }
        response
    }
}

pub(super) async fn response(kind: Kind, state: Arc<RwLock<ServerState>>) -> Response<ApiBody> {
    let cache = Arc::clone(&state.read().await.local_reports);
    let mut updates = cache.updates.subscribe();
    let deadline = tokio::time::Instant::now() + COLD_WAIT;
    loop {
        updates.borrow_and_update();
        let view = {
            let state = state.read().await;
            let runtime = tokio::runtime::Handle::current();
            // Read selection and inspect the cache while holding the same
            // state lock used by configuration updates. A waiting request
            // always rechecks selection before it can publish a report.
            cache.lookup_or_start(kind, &state.providers, Instant::now(), move |providers| {
                runtime.block_on(build_report(kind, &providers))
            })
        };
        if let Some(view) = view {
            return view.response();
        }
        tokio::select! {
            result = updates.changed() => {
                if result.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep_until(deadline) => break,
        }
    }
    preparing_response()
}

fn preparing_response() -> Response<ApiBody> {
    let mut response = json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &serde_json::json!({
            "error": "Local report is still being prepared; retry shortly",
            "retryAfterSeconds": 1,
        }),
    );
    response
        .headers_mut()
        .insert(RETRY_AFTER, hyper::header::HeaderValue::from_static("1"));
    response
}

fn periodic_query(parameters: std::collections::BTreeMap<String, String>) -> Result<ReportQuery> {
    let values = parameters
        .into_iter()
        .map(|(key, value)| {
            let value = if key == "limit" {
                serde_json::Value::from(value.parse::<u32>().map_err(|_| {
                    CautError::Config("Report limit must be an integer from 1 to 1000".into())
                })?)
            } else {
                serde_json::Value::String(value)
            };
            Ok((key, value))
        })
        .collect::<Result<serde_json::Map<String, serde_json::Value>>>()?;
    serde_json::from_value(serde_json::Value::Object(values))
        .map_err(|error| CautError::Config(format!("Invalid report query: {error}")))
}

pub(super) async fn periodic_response(
    query: Option<&str>,
    state: Arc<RwLock<ServerState>>,
) -> Response<ApiBody> {
    let parameters = match super::reads::query_parameters(
        query,
        &["period", "since", "until", "provider", "limit"],
    ) {
        Ok(parameters) => parameters,
        Err(error) => return error.response(),
    };
    let query = match periodic_query(parameters) {
        Ok(query) => query,
        Err(error) => return bad_report_request(&error),
    };
    let cache = Arc::clone(&state.read().await.local_reports);
    let mut updates = cache.updates.subscribe();
    let deadline = tokio::time::Instant::now() + COLD_WAIT;
    loop {
        updates.borrow_and_update();
        let view = {
            let state = state.read().await;
            let now = Utc::now();
            let monitored = local_providers(&state.providers);
            let request = match query.resolve(&monitored, now) {
                Ok(request) => request,
                Err(error) => return bad_report_request(&error),
            };
            if request
                .providers
                .iter()
                .any(|provider| !monitored.contains(provider))
            {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "Requested report providers are not monitored by this server" }),
                );
            }
            let key = ReportKey::Periodic {
                request: request.clone(),
                date: now.date_naive(),
            };
            cache.lookup_or_start(key, &state.providers, Instant::now(), move |_| {
                let mut output = crate::core::report::build_output_at(&request, now)?;
                output.meta.runtime = "daemon".into();
                serde_json::to_string(&output).map_err(CautError::from)
            })
        };
        if let Some(view) = view {
            return view.response();
        }
        tokio::select! {
            result = updates.changed() => {
                if result.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep_until(deadline) => break,
        }
    }
    preparing_response()
}

fn bad_report_request(error: &CautError) -> Response<ApiBody> {
    json_response(
        StatusCode::BAD_REQUEST,
        &serde_json::json!({ "error": error.to_string() }),
    )
}

async fn build_report(kind: Kind, providers: &[Provider]) -> Result<String> {
    match kind {
        Kind::Cost => {
            let mut payloads = Vec::new();
            let mut errors = Vec::new();
            if !providers.is_empty() {
                let scanner = crate::core::cost_scanner::CostScanner::configured()?;
                for &provider in providers {
                    match scanner.scan(provider, false).await {
                        Ok(payload) => payloads.push(payload),
                        Err(error) => errors.push(format!("{}: {error}", provider.cli_name())),
                    }
                }
            }
            serde_json::to_string(&RobotOutput::cost(payloads, errors))
        }
        Kind::Session => serde_json::to_string(
            &crate::cli::session::build_session_output_for_providers(providers)?,
        ),
    }
    .map_err(CautError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn runtime_shutdown_does_not_wait_for_an_unfinished_local_scan() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let cache = Arc::new(LocalReports::default());
            runtime.block_on(async {
                assert!(
                    cache
                        .lookup_or_start(
                            Kind::Cost,
                            &[Provider::Claude],
                            Instant::now(),
                            move |_| {
                                started_tx.send(()).unwrap();
                                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                                Ok("{}".into())
                            }
                        )
                        .is_none()
                );
                tokio::task::yield_now().await;
            });
            drop(runtime);
            stopped_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let stopped = stopped_rx.recv_timeout(Duration::from_secs(3));
        // Always release the scan before asserting, including on a regression.
        release_tx.send(()).unwrap();
        owner.join().unwrap();
        stopped.expect("runtime shutdown must not wait for an active local scan");
    }

    async fn completion(cache: &LocalReports, key: impl Into<ReportKey>) -> Arc<Report> {
        let key = key.into();
        let mut updates = cache.updates.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                updates.borrow_and_update();
                let report = cache.state.lock().unwrap().slots[key.index()]
                    .report
                    .clone()
                    .filter(|report| report.key == key);
                if let Some(report) = report {
                    break report;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("report worker should complete")
    }

    fn period_key(since: &str, limit: u32, date: &str) -> ReportKey {
        let now = chrono::DateTime::parse_from_rfc3339(&format!("{date}T12:00:00Z"))
            .unwrap()
            .with_timezone(&Utc);
        let query: ReportQuery = serde_json::from_value(serde_json::json!({
            "since": since, "until": since, "limit": limit,
        }))
        .unwrap();
        ReportKey::Periodic {
            request: query.resolve(&[Provider::Claude], now).unwrap(),
            date: now.date_naive(),
        }
    }

    #[tokio::test]
    async fn period_cache_never_reuses_other_ranges_limits_or_calendar_dates() {
        let cache = Arc::new(LocalReports::default());
        let keys = [
            period_key("2025-01-01", 20, "2025-02-01"),
            period_key("2025-01-02", 20, "2025-02-01"),
            period_key("2025-01-02", 1, "2025-02-01"),
            period_key("2025-01-02", 1, "2025-02-02"),
        ];
        for (index, key) in keys.into_iter().enumerate() {
            let expected = index.to_string();
            let result = expected.clone();
            assert!(
                cache
                    .lookup_or_start(
                        key.clone(),
                        &[Provider::Claude],
                        Instant::now(),
                        move |_| { Ok(result) }
                    )
                    .is_none(),
                "a different report identity must not return an existing body"
            );
            let report = completion(&cache, key.clone()).await;
            assert_eq!(report.body.as_ref().unwrap().as_ref(), expected.as_bytes());
            let reused = cache
                .lookup_or_start(key, &[Provider::Claude], Instant::now(), |_| {
                    panic!("identical requests should reuse the completed report")
                })
                .unwrap();
            assert_eq!(
                reused.report.body.as_ref().unwrap().as_ref(),
                expected.as_bytes()
            );
        }
        assert_eq!(cache.state.lock().unwrap().slots.len(), 3);
    }

    #[tokio::test]
    async fn distinct_period_requests_keep_one_worker_and_cannot_publish_each_others_body() {
        let cache = Arc::new(LocalReports::default());
        let first = period_key("2025-01-01", 20, "2025-02-01");
        let second = period_key("2025-01-02", 20, "2025-02-01");
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        assert!(
            cache
                .lookup_or_start(
                    first.clone(),
                    &[Provider::Claude],
                    Instant::now(),
                    move |_| {
                        started.send(()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                        Ok("first".into())
                    }
                )
                .is_none()
        );
        running.await.unwrap();
        for key in [&first, &second] {
            assert!(
                cache
                    .lookup_or_start(key.clone(), &[Provider::Claude], Instant::now(), |_| {
                        panic!("another period scan must wait for the actual worker")
                    })
                    .is_none()
            );
        }
        assert_eq!(cache.workers.available_permits(), 1);
        release.send(()).unwrap();
        completion(&cache, first).await;
        assert!(
            cache
                .lookup_or_start(second.clone(), &[Provider::Claude], Instant::now(), |_| {
                    Ok("second".into())
                })
                .is_none()
        );
        let report = completion(&cache, second).await;
        assert_eq!(report.body.as_ref().unwrap().as_ref(), b"second");
    }

    #[tokio::test]
    async fn period_requests_reject_invalid_or_unmonitored_selections_before_scanning() {
        let cache = Arc::new(LocalReports::default());
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Claude],
            local_reports: Arc::clone(&cache),
            ..Default::default()
        }));
        for query in [
            "period=day",
            "period=week&since=2025-01-01",
            "until=2025-01-01",
            "limit=0",
            "limit=1001",
            "limit=1.5",
            "provider=zai",
            "period=week&period=month",
            "since=%FF",
            "since=%2",
            "extra=true",
            "since=2025-01-02&until=2025-01-01",
            "since=9999-01-01",
        ] {
            let response = periodic_response(Some(query), Arc::clone(&state)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        }
        for provider in ["codex", "gemini", "both", "all"] {
            let response =
                periodic_response(Some(&format!("provider={provider}")), Arc::clone(&state)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{provider}");
        }
        let cache = cache.state.lock().unwrap();
        assert!(
            cache
                .slots
                .iter()
                .all(|slot| slot.running_generation.is_none() && slot.report.is_none())
        );
        drop(cache);
    }

    #[tokio::test]
    async fn concurrent_readers_share_a_worker_without_blocking_health_or_cancellation() {
        let cache = Arc::new(LocalReports::default());
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Claude],
            local_reports: Arc::clone(&cache),
            ..Default::default()
        }));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let async_thread = std::thread::current().id();
        assert!(
            cache
                .lookup_or_start(Kind::Cost, &[Provider::Claude], Instant::now(), move |_| {
                    assert_ne!(std::thread::current().id(), async_thread);
                    worker_calls.fetch_add(1, Ordering::SeqCst);
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(r#"{"measured":true}"#.into())
                })
                .is_none()
        );
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .unwrap()
            .unwrap();

        // A single-thread Tokio runtime must still answer other routes while
        // a real blocking scan is held, even under a burst of report readers.
        let readers: Vec<_> = (0..32)
            .map(|_| tokio::spawn(response(Kind::Cost, Arc::clone(&state))))
            .collect();
        let health = tokio::time::timeout(
            Duration::from_secs(1),
            super::super::handle_request(
                hyper::Request::builder()
                    .uri("/health")
                    .header(hyper::header::HOST, "localhost")
                    .body(())
                    .unwrap(),
                Arc::clone(&state),
                Instant::now(),
                super::super::ApiAuth::default(),
                Arc::new(tokio::sync::Mutex::new(
                    crate::core::api_rate_limit::ApiRateLimiter::new(
                        &crate::core::api_rate_limit::ApiRateLimitConfig::default(),
                    )
                    .unwrap(),
                )),
                std::net::IpAddr::from([127, 0, 0, 1]),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        tokio::task::yield_now().await;
        for reader in readers {
            reader.abort();
            assert!(matches!(reader.await, Err(error) if error.is_cancelled()));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.workers.available_permits(), 1);
        assert!(
            cache
                .lookup_or_start(Kind::Cost, &[Provider::Claude], Instant::now(), |_| {
                    panic!("cancelled readers must not launch another scan")
                })
                .is_none()
        );
        release_tx.send(()).unwrap();
        let report = completion(&cache, Kind::Cost).await;
        assert_eq!(
            report.body.as_ref().unwrap().as_ref(),
            br#"{"measured":true}"#
        );
        assert_eq!(cache.workers.available_permits(), 2);
        let result = response(Kind::Cost, state).await;
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(result.headers()["x-caut-report-cache"], "fresh");
        assert_eq!(result.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(result.headers()[AGE], "0");
    }

    #[tokio::test]
    async fn selection_changes_discard_completed_and_inflight_reports() {
        let cache = Arc::new(LocalReports::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        assert!(
            cache
                .lookup_or_start(
                    Kind::Session,
                    &[Provider::Claude],
                    Instant::now(),
                    move |_| {
                        started_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                        Ok(r#"{"account":"previous-selection"}"#.into())
                    }
                )
                .is_none()
        );
        started_rx.await.unwrap();
        cache.select(&[Provider::Gemini]);
        assert!(
            cache
                .lookup_or_start(Kind::Session, &[Provider::Gemini], Instant::now(), |_| {
                    panic!("replacement must wait for the occupied worker slot")
                })
                .is_none()
        );
        let mut updates = cache.updates.subscribe();
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                updates.borrow_and_update();
                if cache.state.lock().unwrap().slots[Kind::Session.index()]
                    .running_generation
                    .is_none()
                {
                    break;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(
            cache.state.lock().unwrap().slots[Kind::Session.index()]
                .report
                .is_none()
        );
        assert!(
            cache
                .lookup_or_start(
                    Kind::Session,
                    &[Provider::Gemini, Provider::Zai, Provider::Gemini],
                    Instant::now(),
                    |providers| {
                        assert_eq!(providers, [Provider::Gemini]);
                        Ok(r#"{"provider":"gemini"}"#.into())
                    },
                )
                .is_none()
        );
        completion(&cache, Kind::Session).await;
        let cached = cache
            .lookup_or_start(Kind::Session, &[Provider::Gemini], Instant::now(), |_| {
                panic!("equivalent selections reuse the same report")
            })
            .unwrap();
        assert_eq!(
            cached.report.body.as_ref().unwrap().as_ref(),
            br#"{"provider":"gemini"}"#
        );

        // Returning to an older selection also cannot reuse its prior receipt.
        cache.select(&[Provider::Claude]);
        assert!(
            cache
                .state
                .lock()
                .unwrap()
                .slots
                .iter()
                .all(|slot| slot.report.is_none())
        );
        assert!(
            cache
                .lookup_or_start(Kind::Session, &[Provider::Claude], Instant::now(), |_| {
                    Ok(r#"{"provider":"claude","new":true}"#.into())
                })
                .is_none()
        );
        let fresh = completion(&cache, Kind::Session).await;
        assert_eq!(
            fresh.body.as_ref().unwrap().as_ref(),
            br#"{"provider":"claude","new":true}"#
        );
    }

    #[tokio::test]
    async fn expiration_refreshes_once_marks_stale_data_and_never_serves_it_forever() {
        let cache = Arc::new(LocalReports::new(Duration::from_secs(5)));
        assert!(
            cache
                .lookup_or_start(Kind::Cost, &[Provider::Codex], Instant::now(), |_| {
                    Ok(r#"{"value":1}"#.into())
                })
                .is_none()
        );
        let first = completion(&cache, Kind::Cost).await;
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let expired = first.completed_at + Duration::from_secs(6);
        let stale = cache
            .lookup_or_start(Kind::Cost, &[Provider::Codex], expired, move |_| {
                release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(r#"{"value":2}"#.into())
            })
            .unwrap()
            .response();
        assert_eq!(stale.status(), StatusCode::OK);
        assert_eq!(stale.headers()[AGE], "6");
        assert_eq!(stale.headers()["x-caut-report-cache"], "stale");
        assert_eq!(stale.headers()["x-caut-report-refresh"], "running");
        assert_eq!(stale.headers()["x-caut-report-ttl-seconds"], "5");
        assert!(
            cache
                .lookup_or_start(
                    Kind::Cost,
                    &[Provider::Codex],
                    first.completed_at + MAX_STALE_AGE + Duration::from_secs(1),
                    |_| panic!("slow refresh must not start a second worker"),
                )
                .is_none()
        );
        let mut updates = cache.updates.subscribe();
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), updates.changed())
            .await
            .unwrap()
            .unwrap();
        let refreshed = completion(&cache, Kind::Cost).await;
        assert_eq!(refreshed.body.as_ref().unwrap().as_ref(), br#"{"value":2}"#);
    }

    #[tokio::test]
    async fn failures_release_workers_and_retry_without_reusing_successful_data() {
        let cache = Arc::new(LocalReports::default());
        assert!(
            cache
                .lookup_or_start(Kind::Cost, &[Provider::Codex], Instant::now(), |_| {
                    Err(CautError::Config("invalid local prices".into()))
                })
                .is_none()
        );
        let failed = completion(&cache, Kind::Cost).await;
        let error = cache
            .lookup_or_start(Kind::Cost, &[Provider::Codex], failed.completed_at, |_| {
                panic!("the error retry cooldown is shared by all readers")
            })
            .unwrap()
            .response();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.headers()["x-caut-report-ttl-seconds"], "2");
        assert_eq!(cache.workers.available_permits(), 2);
        let mut updates = cache.updates.subscribe();
        assert!(
            cache
                .lookup_or_start(
                    Kind::Cost,
                    &[Provider::Codex],
                    failed.completed_at + ERROR_TTL,
                    |_| Ok(r#"{"recovered":true}"#.into()),
                )
                .is_none()
        );
        tokio::time::timeout(Duration::from_secs(3), updates.changed())
            .await
            .unwrap()
            .unwrap();
        let recovered = completion(&cache, Kind::Cost).await;
        assert_eq!(
            recovered.body.as_ref().unwrap().as_ref(),
            br#"{"recovered":true}"#
        );
    }
}
