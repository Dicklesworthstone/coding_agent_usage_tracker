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
use tokio::task::JoinHandle;

use crate::core::provider::Provider;
use crate::core::session_logs::{
    claude_config_dirs, codex_config_dir, gemini_config_dir, scan_sessions_retained,
};
use crate::error::{CautError, Result};
use crate::storage::AppPaths;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Status {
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

impl Problem {
    const fn description(self) -> &'static str {
        match self {
            Self::SourceConfiguration => "local source configuration is unavailable",
            Self::IncompleteCoverage => "some local usage could not be verified",
            Self::HistoryUnavailable => {
                "history storage is unavailable; receipts are not being saved"
            }
            Self::WorkerUnavailable => "the collection worker could not start",
            Self::WorkerFailed => "the collection worker failed",
        }
    }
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
pub struct Health {
    status: Status,
    interval_seconds: u64,
    last_started_at: Option<DateTime<Utc>>,
    last_completed_at: Option<DateTime<Utc>>,
    last_success_at: Option<DateTime<Utc>>,
    completed_batches: u64,
    providers: Vec<ProviderHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selection_problem: Option<Problem>,
}

impl Health {
    pub fn degraded(&self) -> bool {
        self.selection_problem.is_some()
            || self
                .providers
                .iter()
                .any(|provider| !provider.problems.is_empty())
    }

    /// Stable, sanitized messages, without paths, transcript text or counters.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.selection_problem.is_some() {
            warnings.push("Local receipt capture: provider selection is unavailable".into());
        }
        for provider in &self.providers {
            if !provider.problems.is_empty() {
                warnings.push(format!(
                    "{} receipt capture: {}",
                    provider.provider,
                    provider
                        .problems
                        .iter()
                        .map(|problem| problem.description())
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
        }
        warnings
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
pub struct LocalCollection {
    state: Mutex<State>,
    changes: watch::Sender<()>,
    updates: watch::Sender<()>,
}

impl Default for LocalCollection {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changes: watch::channel(()).0,
            updates: watch::channel(()).0,
        }
    }
}

impl LocalCollection {
    pub fn select(&self, providers: &[Provider]) {
        let providers: Vec<_> = Provider::ALL
            .iter()
            .copied()
            .filter(|provider| provider.supports_cost_scan() && providers.contains(provider))
            .collect();
        let mut state = self.lock();
        if state.providers == providers && state.health.selection_problem.is_none() {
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
        self.updates.send_replace(());
    }

    fn selection_failed(&self) {
        let mut state = self.lock();
        if state.health.selection_problem.is_some() {
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        state.providers.clear();
        state.health = Health {
            status: Status::Failed,
            interval_seconds: state.health.interval_seconds,
            selection_problem: Some(Problem::SourceConfiguration),
            ..Health::default()
        };
        drop(state);
        self.changes.send_replace(());
        self.updates.send_replace(());
    }

    pub fn health(&self) -> Health {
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
        drop(state);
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
        drop(state);
        self.updates.send_replace(());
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
        drop(state);
        self.updates.send_replace(());
    }

    pub async fn monitor(self: &Arc<Self>, refresh_interval: Duration) {
        self.monitor_with(refresh_interval, Arc::new(collect_provider))
            .await;
    }

    async fn monitor_selection<S, F>(
        self: &Arc<Self>,
        refresh_interval: Duration,
        mut selection: S,
        scan: Arc<F>,
    ) where
        S: FnMut() -> Result<Vec<Provider>> + Send,
        F: Fn(Provider) -> Scan + Send + Sync + 'static,
    {
        let monitor = self.monitor_with(refresh_interval, scan);
        tokio::pin!(monitor);
        let mut selections = tokio::time::interval(refresh_interval);
        selections.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                // Selection must keep changing while a native scan or quota
                // request is blocked, before another provider can start.
                biased;
                _ = selections.tick() => match selection() {
                    Ok(providers) => self.select(&providers),
                    Err(_) => self.selection_failed(),
                },
                () = &mut monitor => return,
            }
        }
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

/// Own a collector whose selection is independent of quota request progress.
/// Dropping this handle immediately prevents new work, including when its task
/// has not yet been polled or an existing native scan is still blocked.
pub struct CollectionMonitor {
    collection: Arc<LocalCollection>,
    task: JoinHandle<()>,
}

impl CollectionMonitor {
    pub fn start(
        refresh_interval: Duration,
        selection: impl FnMut() -> Result<Vec<Provider>> + Send + 'static,
    ) -> Self {
        Self::start_with(
            refresh_interval.max(Duration::from_secs(1)),
            selection,
            Arc::new(collect_provider),
        )
    }

    fn start_with<S, F>(refresh_interval: Duration, selection: S, scan: Arc<F>) -> Self
    where
        S: FnMut() -> Result<Vec<Provider>> + Send + 'static,
        F: Fn(Provider) -> Scan + Send + Sync + 'static,
    {
        let collection = Arc::new(LocalCollection::default());
        let running = Arc::clone(&collection);
        let task = tokio::spawn(async move {
            running
                .monitor_selection(refresh_interval, selection, scan)
                .await;
        });
        Self { collection, task }
    }

    pub fn health(&self) -> Health {
        self.collection.health()
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.collection.updates.subscribe()
    }
}

impl Drop for CollectionMonitor {
    fn drop(&mut self) {
        self.collection.lock().stopped = true;
        self.task.abort();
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
    async fn provider_selection_reloads_and_recovers_while_a_scan_is_blocked() {
        let selected = Arc::new(Mutex::new(Some(vec![Provider::Claude, Provider::Codex])));
        let selection = Arc::clone(&selected);
        let (started, begun) = oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&observed);
        let monitor =
            CollectionMonitor::start_with(
                Duration::from_millis(20),
                move || {
                    selection.lock().unwrap().clone().ok_or_else(|| {
                        CautError::Config("private-path/private-parser-fragment".into())
                    })
                },
                Arc::new(move |provider| {
                    calls.lock().unwrap().push(provider);
                    let started = started.lock().unwrap().take();
                    if let Some(started) = started {
                        let _ = started.send(());
                        released.lock().unwrap().recv().unwrap();
                    }
                    complete_scan()
                }),
            );
        let mut updates = monitor.subscribe();
        begun.await.unwrap();
        *selected.lock().unwrap() = None;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !monitor.health().degraded() {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(monitor.collection.lock().providers, Vec::<Provider>::new());
        assert_eq!(
            monitor.health().warnings(),
            ["Local receipt capture: provider selection is unavailable"]
        );
        assert_eq!(observed.lock().unwrap().len(), 1);

        *selected.lock().unwrap() = Some(vec![Provider::Gemini, Provider::Zai]);
        tokio::time::timeout(Duration::from_secs(2), async {
            while monitor.collection.lock().providers != [Provider::Gemini] {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        release.send(()).unwrap();
        assert_eq!(
            wait_completed(&monitor.collection).await.status,
            Status::Ready
        );
        assert_eq!(monitor.health().warnings(), Vec::<String>::new());
        drop(monitor);
        let observed = observed.lock().unwrap().clone();
        assert!(observed.len() >= 2);
        assert_eq!(observed[0], Provider::Codex);
        assert!(observed[1..].iter().all(|p| *p == Provider::Gemini));
    }

    #[tokio::test]
    async fn dropping_an_unpolled_monitor_prevents_all_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let monitor = CollectionMonitor::start_with(
            Duration::from_millis(1),
            || Ok(vec![Provider::Claude]),
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                complete_scan()
            }),
        );
        let collection = Arc::clone(&monitor.collection);
        drop(monitor);
        tokio::task::yield_now().await;
        assert!(collection.lock().stopped);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dropping_a_running_monitor_immediately_retires_remaining_providers() {
        let (started, begun) = oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let (finished, completed) = oneshot::channel();
        let finished = Mutex::new(Some(finished));
        let monitor = CollectionMonitor::start_with(
            Duration::from_millis(1),
            || Ok(vec![Provider::Claude, Provider::Codex]),
            Arc::new(move |_| {
                let started = started.lock().unwrap().take();
                if let Some(started) = started {
                    let _ = started.send(());
                }
                released.lock().unwrap().recv().unwrap();
                let finished = finished.lock().unwrap().take();
                if let Some(finished) = finished {
                    let _ = finished.send(());
                }
                complete_scan()
            }),
        );
        begun.await.unwrap();
        let collection = Arc::clone(&monitor.collection);
        let generation = collection.lock().generation;
        drop(monitor);
        assert!(collection.lock().stopped);
        assert!(!collection.start_provider(generation, Provider::Claude));
        assert!(collection.begin().is_none());
        release.send(()).unwrap();
        completed.await.unwrap();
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
            let started = started.lock().unwrap().take();
            if let Some(started) = started {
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
                    let started = started.lock().unwrap().take();
                    if let Some(started) = started {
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
