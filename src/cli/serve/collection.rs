//! Capture native billing receipts even when nobody requests a local report.
//!
//! One detached worker scans the selected providers in sequence. Selection
//! changes retire its health results and prevent it from starting another
//! provider; dropping the monitor prevents subsequent batches without waiting
//! for filesystem reads. Health exposes counts and fixed problem codes only.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::{oneshot, watch};

use crate::core::provider::Provider;
use crate::core::session_logs::{
    claude_config_dirs, codex_config_dir, gemini_config_dir, scan_sessions_retained,
};
use crate::error::{CautError, Result};
use crate::storage::AppPaths;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Status {
    #[default]
    Disabled,
    Starting,
    Collecting,
    Idle,
    Ready,
    Partial,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Problem {
    SourceConfiguration,
    IncompleteCoverage,
    HistoryUnavailable,
    WorkerUnavailable,
    WorkerFailed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderHealth {
    provider: &'static str,
    status: Status,
    last_attempt_at: Option<DateTime<Utc>>,
    last_completed_at: Option<DateTime<Utc>>,
    last_success_at: Option<DateTime<Utc>>,
    source_files: usize,
    sessions: usize,
    responses: usize,
    coverage_issues: usize,
    problems: Vec<Problem>,
}

impl ProviderHealth {
    const fn starting(provider: Provider) -> Self {
        Self {
            provider: provider.cli_name(),
            status: Status::Starting,
            last_attempt_at: None,
            last_completed_at: None,
            last_success_at: None,
            source_files: 0,
            sessions: 0,
            responses: 0,
            coverage_issues: 0,
            problems: Vec::new(),
        }
    }

    fn record(&mut self, scan: &Scan, completed_at: DateTime<Utc>) {
        self.status = if !scan.persisted && scan.problems.is_empty() {
            Status::Idle
        } else if !scan.persisted {
            Status::Failed
        } else if scan.problems.is_empty() {
            Status::Ready
        } else {
            Status::Partial
        };
        self.last_completed_at = Some(completed_at);
        if scan.persisted {
            self.last_success_at = Some(completed_at);
        }
        self.source_files = scan.source_files;
        self.sessions = scan.sessions;
        self.responses = scan.responses;
        self.coverage_issues = scan.coverage_issues;
        self.problems.clone_from(&scan.problems);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Health {
    status: Status,
    interval_seconds: u64,
    last_started_at: Option<DateTime<Utc>>,
    last_completed_at: Option<DateTime<Utc>>,
    last_success_at: Option<DateTime<Utc>>,
    completed_batches: u64,
    providers: Vec<ProviderHealth>,
}

impl Health {
    pub(super) fn degraded(&self) -> bool {
        self.providers
            .iter()
            .any(|provider| !provider.problems.is_empty())
    }
}

#[derive(Debug, Default)]
struct State {
    providers: Vec<Provider>,
    generation: u64,
    running: Option<u64>,
    stopped: bool,
    health: Health,
}

#[derive(Debug)]
pub(super) struct LocalCollection {
    state: Mutex<State>,
    changes: watch::Sender<()>,
}

impl Default for LocalCollection {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changes: watch::channel(()).0,
        }
    }
}

impl LocalCollection {
    pub(super) fn select(&self, providers: &[Provider]) {
        let providers: Vec<_> = Provider::ALL
            .iter()
            .copied()
            .filter(|provider| provider.supports_cost_scan() && providers.contains(provider))
            .collect();
        let mut state = self.lock();
        if state.providers == providers {
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        state.health = Health {
            status: if providers.is_empty() {
                Status::Disabled
            } else {
                Status::Starting
            },
            interval_seconds: state.health.interval_seconds,
            providers: providers
                .iter()
                .map(|provider| ProviderHealth::starting(*provider))
                .collect(),
            ..Health::default()
        };
        state.providers = providers;
        drop(state);
        self.changes.send_replace(());
    }

    pub(super) fn health(&self) -> Health {
        self.lock().health.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn begin(&self) -> Option<(u64, Vec<Provider>)> {
        let mut state = self.lock();
        if state.stopped || state.running.is_some() || state.providers.is_empty() {
            return None;
        }
        state.running = Some(state.generation);
        state.health.status = Status::Collecting;
        state.health.last_started_at = Some(Utc::now());
        for provider in &mut state.health.providers {
            provider.status = Status::Starting;
        }
        Some((state.generation, state.providers.clone()))
    }

    fn start_provider(&self, generation: u64, provider: Provider) -> bool {
        let mut state = self.lock();
        if state.stopped || state.generation != generation {
            return false;
        }
        if let Some(health) = state
            .health
            .providers
            .iter_mut()
            .find(|health| health.provider == provider.cli_name())
        {
            health.status = Status::Collecting;
            health.last_attempt_at = Some(Utc::now());
        }
        true
    }

    fn complete_provider(&self, generation: u64, provider: Provider, scan: &Scan) {
        let mut state = self.lock();
        if state.stopped || state.generation != generation {
            return;
        }
        if let Some(health) = state
            .health
            .providers
            .iter_mut()
            .find(|health| health.provider == provider.cli_name())
        {
            health.record(scan, Utc::now());
        }
    }

    fn finish(&self, generation: u64, failure: Option<Problem>) {
        let mut state = self.lock();
        if state.running == Some(generation) {
            state.running = None;
        }
        if state.stopped || state.generation != generation {
            return;
        }
        let now = Utc::now();
        if let Some(problem) = failure {
            for provider in &mut state.health.providers {
                if matches!(provider.status, Status::Starting | Status::Collecting) {
                    provider.record(&Scan::failed(problem), now);
                }
            }
        }
        let persisted =
            |provider: &ProviderHealth| matches!(provider.status, Status::Ready | Status::Partial);
        let health = &mut state.health;
        health.last_completed_at = Some(now);
        health.completed_batches = health.completed_batches.saturating_add(1);
        if health
            .providers
            .iter()
            .all(|provider| persisted(provider) || provider.status == Status::Idle)
            && health.providers.iter().any(persisted)
        {
            health.last_success_at = Some(now);
        }
        health.status = if health.providers.iter().all(|p| p.status == Status::Idle) {
            Status::Idle
        } else if health
            .providers
            .iter()
            .all(|p| matches!(p.status, Status::Ready | Status::Idle))
        {
            Status::Ready
        } else if health.providers.iter().any(persisted) {
            Status::Partial
        } else {
            Status::Failed
        };
    }

    pub(super) async fn monitor(self: &Arc<Self>, refresh_interval: Duration) {
        self.monitor_with(refresh_interval, Arc::new(collect_provider))
            .await;
    }

    async fn monitor_with<F>(self: &Arc<Self>, refresh_interval: Duration, scan: Arc<F>)
    where
        F: Fn(Provider) -> Scan + Send + Sync + 'static,
    {
        let _stop = StopOnDrop(Arc::clone(self));
        self.lock().health.interval_seconds = refresh_interval.as_secs();
        let mut changes = self.changes.subscribe();
        loop {
            changes.borrow_and_update();
            let Some((generation, providers)) = self.begin() else {
                if changes.changed().await.is_err() {
                    return;
                }
                continue;
            };
            let (done, completed) = oneshot::channel();
            let collection = Arc::clone(self);
            let scan = Arc::clone(&scan);
            let worker = std::thread::Builder::new()
                .name("caut-receipt-collection".into())
                .spawn(move || {
                    for provider in providers {
                        if !collection.start_provider(generation, provider) {
                            break;
                        }
                        collection.complete_provider(generation, provider, &scan(provider));
                    }
                    let _ = done.send(());
                });
            let failure = if worker.is_err() {
                Some(Problem::WorkerUnavailable)
            } else if completed.await.is_err() {
                Some(Problem::WorkerFailed)
            } else {
                None
            };
            self.finish(generation, failure);
            if self.lock().generation != generation {
                continue;
            }
            // Delay from completion; slow filesystems never create a backlog.
            tokio::select! {
                _ = changes.changed() => {}
                () = tokio::time::sleep(refresh_interval) => {}
            }
        }
    }
}

struct StopOnDrop(Arc<LocalCollection>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.lock().stopped = true;
    }
}

#[derive(Default)]
struct Scan {
    persisted: bool,
    source_files: usize,
    sessions: usize,
    responses: usize,
    coverage_issues: usize,
    problems: Vec<Problem>,
}

impl Scan {
    fn failed(problem: Problem) -> Self {
        Self {
            problems: vec![problem],
            ..Self::default()
        }
    }
}

fn roots(provider: Provider) -> Result<Vec<PathBuf>> {
    match provider {
        Provider::Claude => claude_config_dirs().map(|roots| {
            roots
                .into_iter()
                .map(|root| root.join("projects"))
                .collect()
        }),
        Provider::Codex => codex_config_dir()
            .map(|root| vec![root.join("sessions"), root.join("archived_sessions")]),
        Provider::Gemini => gemini_config_dir().map(|root| vec![root.join("tmp")]),
        _ => Err(CautError::Config(
            "No supported local receipt source".into(),
        )),
    }
}

fn collect_provider(provider: Provider) -> Scan {
    let Ok(roots) = roots(provider) else {
        return Scan::failed(Problem::SourceConfiguration);
    };
    let observed = scan_sessions_retained(provider, &roots, &AppPaths::new().history_db_file());
    let mut problems = Vec::new();
    if observed.history_revision.is_none() {
        problems.push(Problem::HistoryUnavailable);
    }
    if !observed.issues.is_empty() {
        problems.push(Problem::IncompleteCoverage);
    }
    Scan {
        persisted: observed
            .history_revision
            .as_ref()
            .is_some_and(|revision| revision.sequence > 0),
        source_files: observed.log_files,
        sessions: observed.sessions.len(),
        responses: observed
            .sessions
            .iter()
            .map(|session| session.responses.len())
            .sum(),
        coverage_issues: observed.issues.len(),
        problems,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn complete_scan() -> Scan {
        Scan {
            persisted: true,
            source_files: 1,
            sessions: 1,
            responses: 1,
            ..Scan::default()
        }
    }

    async fn wait_completed(collection: &LocalCollection) -> Health {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let health = collection.health();
                if health.completed_batches > 0 {
                    return health;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the selected collection must complete")
    }

    #[tokio::test]
    async fn selection_changes_skip_retired_providers_without_overlapping_workers() {
        let collection = Arc::new(LocalCollection::default());
        collection.select(&[Provider::Claude, Provider::Codex]);
        let first = collection.lock().providers[0];
        let (started, begun) = oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&observed);
        let scan = Arc::new(move |provider| {
            calls.lock().unwrap().push(provider);
            if let Some(started) = started.lock().unwrap().take() {
                let _ = started.send(());
                released.lock().unwrap().recv().unwrap();
            }
            complete_scan()
        });
        let running = Arc::clone(&collection);
        let monitor = tokio::spawn(async move {
            running.monitor_with(Duration::from_secs(3600), scan).await;
        });
        begun.await.unwrap();
        collection.select(&[Provider::Gemini, Provider::Zai]);
        assert_eq!(observed.lock().unwrap().as_slice(), &[first]);
        release.send(()).unwrap();
        let health = wait_completed(&collection).await;
        assert_eq!(
            observed.lock().unwrap().as_slice(),
            &[first, Provider::Gemini]
        );
        assert_eq!(health.status, Status::Ready);
        assert_eq!(health.providers.len(), 1);
        assert_eq!(health.providers[0].provider, "gemini");
        monitor.abort();
        let _ = monitor.await;
    }

    #[tokio::test]
    async fn failures_do_not_stop_peers_and_later_batches_recover() {
        let collection = Arc::new(LocalCollection::default());
        collection.select(&[Provider::Claude, Provider::Codex]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let scan = Arc::new(
            move |provider| match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => complete_scan(),
                1 => {
                    assert_eq!(provider, Provider::Claude);
                    Scan::failed(Problem::HistoryUnavailable)
                }
                2 => {
                    released.lock().unwrap().recv().unwrap();
                    complete_scan()
                }
                _ => complete_scan(),
            },
        );
        let running = Arc::clone(&collection);
        let monitor = tokio::spawn(async move {
            running.monitor_with(Duration::from_secs(3600), scan).await;
        });
        let partial = wait_completed(&collection).await;
        assert_eq!(partial.status, Status::Partial);
        assert!(partial.last_success_at.is_none());
        let claude = partial
            .providers
            .iter()
            .find(|p| p.provider == "claude")
            .unwrap();
        assert!(claude.last_success_at.is_none());
        let codex = partial
            .providers
            .iter()
            .find(|p| p.provider == "codex")
            .unwrap();
        assert!(codex.last_success_at.is_some());
        collection.changes.send_replace(());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while collection.health().last_success_at.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(collection.health().status, Status::Ready);
        monitor.abort();
        let _ = monitor.await;
    }

    #[test]
    fn empty_selection_does_not_claim_success() {
        let collection = LocalCollection::default();
        collection.select(&[Provider::Zai, Provider::VertexAI]);
        assert!(collection.begin().is_none());
        let health = collection.health();
        assert_eq!(health.status, Status::Disabled);
        assert!(health.providers.is_empty());
        assert!(health.last_success_at.is_none());
    }

    #[test]
    fn unfinished_collection_never_holds_runtime_shutdown_or_starts_another_provider() {
        let (started, begun) = oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let (stopped, shutdown) = std::sync::mpsc::channel();
        let (finished, complete) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let owner = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let collection = Arc::new(LocalCollection::default());
                collection.select(&[Provider::Claude, Provider::Codex]);
                let scan = Arc::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    if let Some(started) = started.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    released.lock().unwrap().recv().unwrap();
                    let _ = finished.send(());
                    complete_scan()
                });
                let monitor = tokio::spawn(async move {
                    collection
                        .monitor_with(Duration::from_millis(1), scan)
                        .await;
                });
                begun.await.unwrap();
                monitor.abort();
                let _ = monitor.await;
            });
            drop(runtime);
            let _ = stopped.send(());
        });
        let result = shutdown.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        complete.recv_timeout(Duration::from_secs(2)).unwrap();
        owner.join().unwrap();
        result.expect("dropping the runtime must not wait for a filesystem scan");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
