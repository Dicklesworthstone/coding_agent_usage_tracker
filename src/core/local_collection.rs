//! Capture native billing receipts even when nobody requests a local report.
//!
//! One detached worker scans the selected providers in sequence. Selection
//! changes retire its health results and prevent it from starting another
//! provider; dropping the monitor prevents subsequent batches without waiting
//! for filesystem reads. Health exposes counts and fixed problem codes only.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::core::provider::Provider;
use crate::core::session_logs::{
    RetainedSessionScan, collect_logs_for, local_receipt_dirs, scan_sessions_retained,
};
#[cfg(test)]
use crate::error::CautError;
use crate::error::Result;
use crate::storage::session_history::{ArchiveRevision, collection_revision};
use crate::storage::{AppPaths, Config};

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
        self.monitor_with(refresh_interval, Arc::new(collection_scanner()))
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
            Arc::new(collection_scanner()),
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

#[derive(Clone, Default)]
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
    local_receipt_dirs(provider)
}

/// Keep only verified health counts in memory. A new process/parser always
/// rereads receipts; no partial report or receipt payload is cached here.
#[derive(Default)]
struct ReceiptCollector {
    checkpoints: Mutex<HashMap<Provider, CollectionCheckpoint>>,
}

struct CollectionCheckpoint {
    stamp: CollectionStamp,
    scan: Scan,
}

fn collection_scanner() -> impl Fn(Provider) -> Scan + Send + Sync {
    let collector = ReceiptCollector::default();
    move |provider| {
        let Ok(roots) = roots(provider) else {
            collector.clear(provider);
            return Scan::failed(Problem::SourceConfiguration);
        };
        let history = AppPaths::new().history_db_file();
        collector.collect_with(provider, &roots, &history, || {
            scan_sessions_retained(provider, &roots, &history)
        })
    }
}

impl ReceiptCollector {
    fn clear(&self, provider: Provider) {
        self.checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&provider);
    }

    fn collect_with(
        &self,
        provider: Provider,
        roots: &[PathBuf],
        history: &Path,
        collect: impl FnOnce() -> RetainedSessionScan,
    ) -> Scan {
        let before = CollectionStamp::read(provider, roots, history)
            .ok()
            .flatten();
        // Remove a checkpoint before fallible work. Failed/partial scans must
        // never leave earlier success available for a later shortcut.
        let checkpoint = self
            .checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&provider);
        if let Some(checkpoint) = checkpoint
            && before.as_ref() == Some(&checkpoint.stamp)
        {
            let scan = checkpoint.scan.clone();
            self.save(provider, checkpoint);
            return scan;
        }

        let observed = collect();
        let scan = summarize_scan(&observed);
        if scan.persisted
            && scan.problems.is_empty()
            && let Some(before) = before
            && let Ok(Some(after)) = CollectionStamp::read(provider, roots, history)
            // A later raw DB write may leave the scope revision unchanged.
            // Never stamp that write onto an earlier healthy observation.
            // Newly ingested archives need one further quiet verification.
            && before == after
            && observed.history_revision.as_ref() == Some(&after.revision)
        {
            self.save(
                provider,
                CollectionCheckpoint {
                    stamp: after,
                    scan: scan.clone(),
                },
            );
        }
        scan
    }

    fn save(&self, provider: Provider, checkpoint: CollectionCheckpoint) {
        self.checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider, checkpoint);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CollectionStamp {
    roots: Vec<PathBuf>,
    history: PathBuf,
    compaction_enabled: bool,
    prune_interval_hours: i64,
    sources: Vec<(PathBuf, Option<FileStamp>)>,
    archive: [Option<FileStamp>; 2],
    revision: ArchiveRevision,
}

impl CollectionStamp {
    fn read(provider: Provider, roots: &[PathBuf], history: &Path) -> Result<Option<Self>> {
        // File identity and change time are required to detect replacements
        // and same-size rewrites with restored mtimes. Other platforms retain
        // full collection until they have an equally reliable metadata probe.
        if !cfg!(unix) {
            return Ok(None);
        }
        let policy = Config::load_for_invocation()?.storage.retention_policy()?;
        // The full path applies expiry at ingest and checks automatic pruning.
        // Leave all bounded policies there, including a newly changed policy.
        if policy.detailed_retention_days.is_some()
            || policy.aggregate_retention_days.is_some()
            || policy.max_size_bytes.is_some()
        {
            return Ok(None);
        }
        let roots: Vec<_> = roots
            .iter()
            .map(std::path::absolute)
            .collect::<std::io::Result<_>>()?;
        let history = std::path::absolute(history)?;
        let sources = source_manifest(provider, &roots)?;
        let archive = archive_manifest(&history)?;
        // Reading just the revision could hide newly read-only storage. This
        // probe obtains write admission and rolls back without touching receipts.
        let revision = collection_revision(&history, provider, &roots)?;
        if archive != archive_manifest(&history)? || sources != source_manifest(provider, &roots)? {
            return Ok(None);
        }
        Ok(Some(Self {
            roots,
            history,
            compaction_enabled: policy.compaction_enabled,
            prune_interval_hours: policy.prune_interval_hours,
            sources,
            archive,
            revision,
        }))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(metadata) if !metadata.is_file() => {
                return Err(std::io::Error::other(
                    "collection input is not a regular file",
                ));
            }
            Ok(_) => {}
        }
        // Opening verifies read access as well as stat access, without reading
        // transcript content or deserializing retained JSON.
        let metadata = File::open(path)?.metadata()?;
        Ok(Some(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        }))
    }
}

fn source_manifest(
    provider: Provider,
    roots: &[PathBuf],
) -> std::io::Result<Vec<(PathBuf, Option<FileStamp>)>> {
    let mut paths = BTreeSet::new();
    let mut issues = Vec::new();
    for root in roots {
        collect_logs_for(provider, root, &mut paths, &mut issues);
    }
    if !issues.is_empty() {
        return Err(std::io::Error::other(
            "native source discovery is incomplete",
        ));
    }
    let mut manifest = Vec::new();
    let mut markers = BTreeSet::new();
    for path in paths {
        let stamp = FileStamp::read(&path)?
            .ok_or_else(|| std::io::Error::other("native source disappeared"))?;
        if provider == Provider::Gemini
            && let Some(project) = path
                .ancestors()
                .find(|path| path.file_name().is_some_and(|name| name == "chats"))
                .and_then(Path::parent)
        {
            markers.insert(project.join(".project_root"));
        }
        manifest.push((path, Some(stamp)));
    }
    for marker in markers {
        let stamp = FileStamp::read(&marker)?;
        manifest.push((marker, stamp));
    }
    Ok(manifest)
}

fn archive_manifest(history: &Path) -> std::io::Result<[Option<FileStamp>; 2]> {
    let mut wal = history.as_os_str().to_os_string();
    wal.push("-wal");
    Ok([FileStamp::read(history)?, FileStamp::read(Path::new(&wal))?])
}

fn summarize_scan(observed: &RetainedSessionScan) -> Scan {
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

    #[cfg(unix)]
    struct CollectionFixture {
        directory: tempfile::TempDir,
        previous_config: Option<std::ffi::OsString>,
        _environment: crate::test_utils::EnvLockGuard,
        collector: ReceiptCollector,
        full_scans: std::cell::Cell<usize>,
        provider: Provider,
        roots: Vec<PathBuf>,
        history: PathBuf,
    }

    #[cfg(unix)]
    impl CollectionFixture {
        #[allow(unsafe_code)]
        fn new(provider: Provider) -> Self {
            let environment = crate::test_utils::lock_env();
            let directory = tempfile::tempdir().unwrap();
            let config = directory.path().join("config.toml");
            fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
            let previous_config = std::env::var_os("CAUT_CONFIG");
            // SAFETY: The fixture owns the shared environment lock until Drop.
            unsafe {
                std::env::set_var("CAUT_CONFIG", &config);
            }
            let roots = vec![directory.path().join("native")];
            let history = directory.path().join("history.sqlite");
            fs::create_dir(&roots[0]).unwrap();
            Self {
                directory,
                previous_config,
                _environment: environment,
                collector: ReceiptCollector::default(),
                full_scans: std::cell::Cell::new(0),
                provider,
                roots,
                history,
            }
        }

        fn collect(&self) -> Scan {
            self.collector
                .collect_with(self.provider, &self.roots, &self.history, || {
                    self.full_scans.set(self.full_scans.get() + 1);
                    scan_sessions_retained(self.provider, &self.roots, &self.history)
                })
        }

        fn warm(&self) {
            // First ingest changes storage. One additional quiet full scan
            // verifies the exact archive that subsequent attempts may reuse.
            for _ in 0..3 {
                let scan = self.collect();
                assert!(scan.persisted);
                assert_eq!(scan.problems, []);
            }
            assert_eq!(self.full_scans.get(), 2);
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.roots[0].join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            path
        }

        fn receipt(input: i64) -> String {
            serde_json::json!({
                "sessionId": "session", "type": "assistant", "cwd": "/work/project",
                "timestamp": Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc(),
                "message": {"id": "response", "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": input, "output_tokens": 0}}
            })
            .to_string()
        }

        fn archived_input(&self) -> i64 {
            let connection = rusqlite::Connection::open_with_flags(
                &self.history,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let document: String = connection
                .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let document: serde_json::Value = serde_json::from_str(&document).unwrap();
            document["responses"][0]["tokens"]["input"]
                .as_i64()
                .unwrap()
        }
    }

    #[cfg(unix)]
    impl Drop for CollectionFixture {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: The environment guard is still owned until fields drop.
            unsafe {
                if let Some(previous) = &self.previous_config {
                    std::env::set_var("CAUT_CONFIG", previous);
                } else {
                    std::env::remove_var("CAUT_CONFIG");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn selected_codex_homes_invalidate_collection_and_keep_separate_archives() {
        let mut fixture = CollectionFixture::new(Provider::Codex);
        let primary = fixture.directory.path().join("personal");
        let extra = fixture.directory.path().join("work");
        let primary_roots = crate::core::session_logs::codex_session_dirs(&[primary]);
        let receipt = |id| {
            serde_json::json!({
                "type": "response.completed", "timestamp": Utc::now(),
                "response": {"object": "response", "id": id, "model": "gpt-4o",
                    "usage": {"input_tokens": 1_000, "output_tokens": 100}}
            })
            .to_string()
        };
        fixture.roots.clone_from(&primary_roots);
        fixture.write("personal.jsonl", &receipt("resp_personal"));
        fixture.warm();
        let original =
            collection_revision(&fixture.history, Provider::Codex, &fixture.roots).unwrap();
        fs::create_dir_all(extra.join("sessions")).unwrap();
        let extra_log = extra.join("sessions/work.jsonl");
        fs::write(&extra_log, receipt("resp_work")).unwrap();
        fixture
            .roots
            .extend(crate::core::session_logs::codex_session_dirs(&[extra]));
        let combined = fixture.collect();
        assert_eq!(combined.responses, 2);
        assert_eq!(combined.problems, []);
        assert!(combined.persisted);
        assert_ne!(
            collection_revision(&fixture.history, Provider::Codex, &fixture.roots).unwrap(),
            original
        );
        fixture.collect();
        let verified_scans = fixture.full_scans.get();
        assert_eq!(fixture.collect().responses, 2);
        assert_eq!(fixture.full_scans.get(), verified_scans);
        let all_roots = fixture.roots.clone();
        fixture.roots = primary_roots;
        assert_eq!(fixture.collect().responses, 1);
        assert!(fixture.full_scans.get() > verified_scans);
        assert_eq!(
            collection_revision(&fixture.history, Provider::Codex, &fixture.roots).unwrap(),
            original,
            "selecting another home must not mutate the original archive scope"
        );
        fs::rename(extra_log, fixture.directory.path().join("work.backup")).unwrap();
        fixture.roots = all_roots;
        let rotated = fixture.collect();
        drop(fixture);
        assert_eq!(rotated.responses, 2);
        assert!(rotated.persisted);
        assert!(rotated.problems.contains(&Problem::IncompleteCoverage));
    }

    #[cfg(unix)]
    #[test]
    fn selected_claude_profiles_invalidate_collection_and_keep_separate_archives() {
        let mut fixture = CollectionFixture::new(Provider::Claude);
        let primary = fixture.directory.path().join("personal/projects");
        let extra = fixture.directory.path().join("work/projects");
        let receipt = |id| {
            serde_json::json!({
                "type": "assistant", "sessionId": id, "timestamp": Utc::now(),
                "message": {"id": id, "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 1_000, "output_tokens": 100}}
            })
            .to_string()
        };
        fixture.roots = vec![primary.clone()];
        fixture.write("personal.jsonl", &receipt("personal"));
        fixture.warm();
        let original =
            collection_revision(&fixture.history, Provider::Claude, &fixture.roots).unwrap();
        fs::create_dir_all(&extra).unwrap();
        let extra_log = extra.join("work.jsonl");
        fs::write(&extra_log, receipt("work")).unwrap();
        fixture.roots.push(extra);
        let combined = fixture.collect();
        assert_eq!(combined.responses, 2);
        assert_eq!(combined.problems, []);
        assert!(combined.persisted);
        fixture.collect();
        let verified_scans = fixture.full_scans.get();
        assert_eq!(fixture.collect().responses, 2);
        assert_eq!(fixture.full_scans.get(), verified_scans);
        let all_roots = fixture.roots.clone();
        fixture.roots = vec![primary];
        assert_eq!(fixture.collect().responses, 1);
        assert!(fixture.full_scans.get() > verified_scans);
        assert_eq!(
            collection_revision(&fixture.history, Provider::Claude, &fixture.roots).unwrap(),
            original,
            "another profile must not change the original retained scope"
        );
        fs::rename(extra_log, fixture.directory.path().join("work.backup")).unwrap();
        fixture.roots = all_roots;
        let rotated = fixture.collect();
        drop(fixture);
        assert_eq!(rotated.responses, 2);
        assert!(rotated.persisted);
        assert!(rotated.problems.contains(&Problem::IncompleteCoverage));
    }

    #[cfg(unix)]
    #[test]
    fn compressed_codex_collection_tracks_transitions_and_recovers_logical_source_coverage() {
        let fixture = CollectionFixture::new(Provider::Codex);
        let plain = fixture.roots[0].join("rollout.jsonl");
        let compressed = plain.with_extension("jsonl.zst");
        let receipt = |id, input| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "response.completed", "timestamp": Utc::now(),
                    "response": {"object": "response", "id": id, "model": "gpt-4o",
                        "usage": {"input_tokens": input, "output_tokens": 100}}
                })
            )
        };
        let original = receipt("resp_original", 1_000);
        let bytes = zstd::stream::encode_all(original.as_bytes(), 3).unwrap();
        fs::write(&compressed, &bytes).unwrap();
        fixture.warm();
        assert_eq!(fixture.archived_input(), 1_000);
        let initial_scans = fixture.full_scans.get();

        fs::write(&plain, &original).unwrap();
        let materialized = fixture.collect();
        assert_eq!(materialized.source_files, 1);
        assert_eq!(materialized.responses, 1);
        assert_eq!(materialized.problems, []);
        assert_eq!(fixture.full_scans.get(), initial_scans + 1);

        // Fail after a complete receipt. It remains available, with persistent
        // incomplete coverage; repeated polls must not reuse a healthy result.
        let mut damaged = bytes;
        damaged.extend_from_slice(b"truncated-next-frame");
        fs::write(&compressed, damaged).unwrap();
        fs::rename(&plain, fixture.directory.path().join("plain.backup")).unwrap();
        for _ in 0..2 {
            let before = fixture.full_scans.get();
            let partial = fixture.collect();
            assert_eq!(partial.source_files, 1);
            assert_eq!(partial.responses, 1);
            assert!(partial.persisted);
            assert!(partial.problems.contains(&Problem::IncompleteCoverage));
            assert_eq!(fixture.full_scans.get(), before + 1);
            assert_eq!(fixture.archived_input(), 1_000);
        }

        // Native resumption repairs the same logical source despite its new
        // extension, clears prior damage, and retains both billing identities.
        fs::write(
            &plain,
            format!("{original}{}", receipt("resp_resumed", 2_000)),
        )
        .unwrap();
        let recovered = fixture.collect();
        assert_eq!(recovered.source_files, 1);
        assert_eq!(recovered.sessions, 1);
        assert_eq!(recovered.responses, 2);
        assert_eq!(recovered.problems, []);
        assert!(recovered.persisted);
        fs::rename(&plain, fixture.directory.path().join("resumed.backup")).unwrap();
        fs::rename(
            &compressed,
            fixture.directory.path().join("compressed.backup"),
        )
        .unwrap();
        let retained = fixture.collect();
        drop(fixture);
        assert_eq!(retained.source_files, 0);
        assert_eq!(retained.responses, 2);
        assert!(retained.persisted);
        assert!(retained.problems.contains(&Problem::IncompleteCoverage));
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_collection_skips_receipt_reads_and_rechecks_replacement_damage_and_removal() {
        use std::io::Write;
        let fixture = CollectionFixture::new(Provider::Claude);
        let source = fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        for _ in 0..3 {
            let scan = fixture.collect();
            assert!(scan.persisted);
            assert_eq!(scan.responses, 1);
            assert_eq!(scan.problems, []);
        }
        assert_eq!(
            fixture.full_scans.get(),
            2,
            "after ingest and quiet verification, unchanged collection must skip the full parser/reconciler"
        );
        assert_eq!(fixture.archived_input(), 1_000);
        let original = source.metadata().unwrap();
        let replacement = fixture.directory.path().join("replacement.jsonl");
        fs::write(&replacement, CollectionFixture::receipt(2_000)).unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(original.modified().unwrap())
            .unwrap();
        assert_eq!(replacement.metadata().unwrap().len(), original.len());
        fs::rename(&source, fixture.directory.path().join("original.jsonl")).unwrap();
        fs::rename(replacement, &source).unwrap();
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 3);
        assert_eq!(fixture.archived_input(), 2_000);
        writeln!(
            fs::File::options().append(true).open(&source).unwrap(),
            "\n{{broken"
        )
        .unwrap();
        for expected in [4, 5] {
            assert!(
                fixture
                    .collect()
                    .problems
                    .contains(&Problem::IncompleteCoverage)
            );
            assert_eq!(
                fixture.full_scans.get(),
                expected,
                "partial scans must not be cached"
            );
        }
        fs::rename(&source, fixture.directory.path().join("rotated.jsonl")).unwrap();
        let retained = fixture.collect();
        assert_eq!(fixture.full_scans.get(), 6);
        assert_eq!(retained.source_files, 0);
        assert_eq!(retained.responses, 1);
        assert!(retained.problems.contains(&Problem::IncompleteCoverage));
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_sources_never_hide_archive_corruption_or_reuse_success_after_repair() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture.warm();
        let backup = fixture.directory.path().join("healthy.sqlite");
        fs::copy(&fixture.history, &backup).unwrap();
        let connection = rusqlite::Connection::open(&fixture.history).unwrap();
        connection
            .execute("UPDATE session_usage_archive SET usage_json='{}'", [])
            .unwrap();
        drop(connection);
        let failed = fixture.collect();
        assert_eq!(fixture.full_scans.get(), 3);
        assert!(!failed.persisted);
        assert!(failed.problems.contains(&Problem::HistoryUnavailable));
        fs::rename(
            &fixture.history,
            fixture.directory.path().join("corrupt.sqlite"),
        )
        .unwrap();
        fs::copy(backup, &fixture.history).unwrap();
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(
            fixture.full_scans.get(),
            4,
            "restored storage must be reverified through collection"
        );
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 4);
        assert_eq!(fixture.archived_input(), 1_000);
    }

    #[cfg(unix)]
    #[test]
    fn collection_invalidates_a_same_sequence_divergent_archive_restore() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture.warm();
        let original =
            collection_revision(&fixture.history, fixture.provider, &fixture.roots).unwrap();
        let other = fixture.directory.path().join("other.sqlite");
        let receipt = fixture.directory.path().join("other.jsonl");
        fs::write(&receipt, CollectionFixture::receipt(3_000)).unwrap();
        let parsed =
            crate::core::session_logs::parse_session_logs(&receipt, fixture.provider).unwrap();
        let restored = crate::storage::session_history::reconcile(
            &other,
            fixture.provider,
            &fixture.roots,
            parsed.sessions,
            &[],
            &[],
            &crate::storage::RetentionPolicy::default(),
        )
        .unwrap();
        assert_eq!(restored.revision.sequence, original.sequence);
        assert_ne!(restored.revision.token, original.token);
        fs::copy(other, &fixture.history).unwrap();
        let scan = fixture.collect();
        assert!(scan.persisted);
        assert_eq!(scan.problems, []);
        assert_eq!(fixture.full_scans.get(), 3);
        assert_eq!(fixture.archived_input(), 3_000);
    }

    #[cfg(unix)]
    #[test]
    fn gemini_project_marker_changes_invalidate_unchanged_conversation_receipts() {
        let fixture = CollectionFixture::new(Provider::Gemini);
        fixture.write("project/chats/session.json", &serde_json::json!({
            "sessionId": "session", "messages": [{"id": "response", "type": "gemini",
                "timestamp": "2026-12-01T12:00:00Z", "model": "gemini-2.5-pro",
                "tokens": {"input": 100, "output": 10, "cached": 0, "thoughts": 0, "tool": 0, "total": 110}}]
        }).to_string());
        fixture.warm();
        fixture.write("project/.project_root", "/work/alpha");
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 3);
        fixture.write("project/.project_root", "/work/beta");
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 4);
        let connection = rusqlite::Connection::open(&fixture.history).unwrap();
        let document: String = connection
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        drop(connection);
        drop(fixture);
        let document: serde_json::Value = serde_json::from_str(&document).unwrap();
        assert_eq!(document["responses"][0]["project"]["status"], "ambiguous");
    }

    #[cfg(unix)]
    #[test]
    fn bounded_retention_and_explicit_pruning_cannot_use_an_unlimited_checkpoint() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture.warm();
        let config = fixture.directory.path().join("config.toml");
        fs::write(&config, "[storage]\nretention = 30\n").unwrap();
        fixture.collect();
        fixture.collect();
        assert_eq!(
            fixture.full_scans.get(),
            4,
            "finite policies must keep ingest expiry and pruning active"
        );
        fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        fixture.collect();
        assert_eq!(fixture.full_scans.get(), 5);
        let connection = rusqlite::Connection::open(&fixture.history).unwrap();
        assert_eq!(
            crate::storage::session_history::prune_before(
                &connection,
                Utc::now() + chrono::Duration::days(1)
            )
            .unwrap(),
            1
        );
        drop(connection);
        let scan = fixture.collect();
        assert_eq!(fixture.full_scans.get(), 6);
        assert!(scan.problems.contains(&Problem::IncompleteCoverage));
        assert_eq!(scan.responses, 1);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_configuration_and_unavailable_history_never_reuse_a_successful_checkpoint() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture.warm();
        let config = fixture.directory.path().join("config.toml");
        fs::write(&config, "[storage]\nretention = 0\n").unwrap();
        let invalid = fixture.collect();
        assert!(!invalid.persisted);
        assert!(invalid.problems.contains(&Problem::HistoryUnavailable));
        assert_eq!(fixture.full_scans.get(), 3);
        fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 4);
        let backup = fixture.directory.path().join("saved-history.sqlite");
        fs::rename(&fixture.history, &backup).unwrap();
        fs::create_dir(&fixture.history).unwrap();
        let unavailable = fixture.collect();
        assert!(!unavailable.persisted);
        assert!(unavailable.problems.contains(&Problem::HistoryUnavailable));
        assert_eq!(fixture.full_scans.get(), 5);
        fs::rename(
            &fixture.history,
            fixture.directory.path().join("blocking-directory"),
        )
        .unwrap();
        fs::rename(backup, &fixture.history).unwrap();
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 6);
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 6);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_change_during_collection_cannot_be_stamped_onto_an_older_observation() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture
            .collector
            .collect_with(fixture.provider, &fixture.roots, &fixture.history, || {
                fixture.full_scans.set(fixture.full_scans.get() + 1);
                let observed =
                    scan_sessions_retained(fixture.provider, &fixture.roots, &fixture.history);
                fixture.write("session.jsonl", &CollectionFixture::receipt(2_000));
                observed
            });
        assert_eq!(fixture.archived_input(), 1_000);
        assert_eq!(fixture.collect().problems, []);
        assert_eq!(fixture.full_scans.get(), 2);
        assert_eq!(fixture.archived_input(), 2_000);
    }

    #[cfg(unix)]
    #[test]
    fn archive_corruption_after_collection_cannot_be_cached_as_an_earlier_success() {
        let fixture = CollectionFixture::new(Provider::Claude);
        fixture.write("session.jsonl", &CollectionFixture::receipt(1_000));
        fixture.warm();
        // Change the native manifest to require a new full scan, while leaving
        // the resulting receipt itself identical to its retained observation.
        fixture.write(
            "session.jsonl",
            &format!("{}\n", CollectionFixture::receipt(1_000)),
        );
        let observed = fixture.collector.collect_with(
            fixture.provider,
            &fixture.roots,
            &fixture.history,
            || {
                fixture.full_scans.set(fixture.full_scans.get() + 1);
                let observed =
                    scan_sessions_retained(fixture.provider, &fixture.roots, &fixture.history);
                // This write bypasses the normal archive revision update. It
                // occurs after verification but before the cache stamp is read.
                let connection = rusqlite::Connection::open(&fixture.history).unwrap();
                connection
                    .execute("UPDATE session_usage_archive SET usage_json='{}'", [])
                    .unwrap();
                observed
            },
        );
        assert!(observed.persisted);
        assert_eq!(observed.problems, []);
        assert_eq!(fixture.full_scans.get(), 3);
        for expected in [4, 5] {
            let failed = fixture.collect();
            assert_eq!(fixture.full_scans.get(), expected);
            assert!(!failed.persisted);
            assert!(failed.problems.contains(&Problem::HistoryUnavailable));
        }
    }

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
