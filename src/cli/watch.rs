//! Watch mode support for the usage command.
//!
//! Provides the core loop and state management for continuous updates.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::{Duration, Instant, sleep};

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::cli::polling::UsagePoller;
use crate::cli::usage::{UsageResults, render_usage_results, resolve_usage_providers};
use crate::core::budget_alerts::{BudgetAlert, BudgetAlertMonitor};
use crate::core::budget_status::{
    BudgetConfiguration, BudgetHealth, BudgetReport, CostBudgetStatus,
    evaluate_budget_configuration,
};
use crate::core::local_collection::CollectionMonitor;
use crate::core::models::UsageCacheInfo;
use crate::core::quota_alerts::{
    AlertOrigin, BudgetAlertDelivery, QuotaAlertConfig, QuotaAlertMonitor, QuotaAlerts,
};
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

/// Cost scans are independent of the provider refresh interval and never overlap.
const BUDGET_CHECK_INTERVAL: Duration = Duration::from_secs(60);
const BUDGET_RELOAD_INTERVAL: Duration = Duration::from_secs(1);
const MAX_BUDGET_CONFIG_BYTES: u64 = 1024 * 1024;
type BudgetWindowKey = (String, &'static str, DateTime<Utc>);

/// State tracking across watch iterations.
#[derive(Debug, Default)]
pub struct WatchState {
    pub last_results: Option<Vec<crate::core::models::ProviderPayload>>,
    pub last_errors: Vec<String>,
    pub last_fetch_at: Option<DateTime<Utc>>,
    pub fetch_count: u64,
    pub error_count: u64,
    pub last_error: Option<CautError>,
}

impl WatchState {
    /// Create a new watch state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Update state with the latest fetch results.
    pub(crate) fn update(&mut self, results: Result<UsageResults>) {
        self.fetch_count += 1;
        match results {
            Ok(results) => {
                self.last_results = Some(results.payloads);
                self.last_errors = results.errors;
                self.last_fetch_at = Some(Utc::now());
                if self.last_errors.is_empty() {
                    self.last_error = None;
                } else {
                    self.error_count += 1;
                    self.last_error = Some(CautError::PartialFailure {
                        failed: self.last_errors.len(),
                    });
                }
            }
            Err(e) => {
                self.error_count += 1;
                self.last_errors = vec![e.to_string()];
                let now = Utc::now();
                for payload in self.last_results.get_or_insert_with(Vec::new) {
                    let observed_at = payload
                        .cache
                        .as_ref()
                        .map_or(payload.usage.updated_at, |cache| cache.cached_at);
                    let age_seconds =
                        u64::try_from((now - observed_at).num_seconds().max(0)).unwrap_or(u64::MAX);
                    payload.forecasts = None;
                    payload.cache = Some(UsageCacheInfo {
                        cached_at: observed_at,
                        age_seconds,
                        stale: observed_at > now || age_seconds > DEFAULT_OFFLINE_TTL_SECS,
                        reason: "fallback".to_string(),
                        fetch_error: Some(e.to_string()),
                    });
                }
                self.last_error = Some(e);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BudgetSignal {
    health: BudgetHealth,
    threshold: Option<u8>,
    coverage_complete: bool,
}

impl BudgetSignal {
    fn from_status(status: &CostBudgetStatus) -> Self {
        let health = if !status.coverage_complete && status.health == BudgetHealth::Ok {
            BudgetHealth::Unknown
        } else {
            status.health
        };
        Self {
            health,
            threshold: status.reached_threshold_percent,
            coverage_complete: status.coverage_complete,
        }
    }

    const fn needs_attention(self) -> bool {
        matches!(
            self.health,
            BudgetHealth::Warning | BudgetHealth::Exceeded | BudgetHealth::Unknown
        )
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct QuotaBudgetKey {
    provider: String,
    account: Option<String>,
    period: &'static str,
    window: Option<&'static str>,
    scope: Option<String>,
    kind: Option<String>,
    reset: Option<DateTime<Utc>>,
}

/// Only transitions matter: changes within a budget band must not spam.
#[derive(Default)]
struct BudgetAlerts {
    windows: BTreeMap<BudgetWindowKey, BudgetSignal>,
    quotas: BTreeMap<
        QuotaBudgetKey,
        (
            BudgetHealth,
            crate::core::budget_status::QuotaEvidence,
            Option<u8>,
        ),
    >,
    unsupported: BTreeMap<String, Vec<String>>,
    failure: Option<String>,
}

impl BudgetAlerts {
    fn record_failure(&mut self, message: &str) -> Vec<String> {
        if self.failure.as_deref() == Some(message) {
            return Vec::new();
        }
        self.failure = Some(message.to_string());
        // Once observation has failed, fresh warnings after recovery are useful.
        self.windows.clear();
        self.quotas.clear();
        self.unsupported.clear();
        vec![format!(
            "[budget] monitoring unavailable: {}; spending is unknown",
            safe_line(message)
        )]
    }

    fn record_report(&mut self, report: &BudgetReport) -> Vec<String> {
        if !report.configuration_present {
            return self.record_failure(&format!(
                "configuration {} does not exist; create it with caut budget init or correct CAUT_BUDGETS",
                report.config_path
            ));
        }
        self.failure = None;
        let mut messages = Vec::new();
        let mut windows = BTreeMap::new();
        let mut unsupported = BTreeMap::new();
        let mut quotas = BTreeMap::new();
        if let Some(aggregate) = &report.aggregate {
            let scope = format!("aggregate ({})", aggregate.providers.join(" + "));
            for budget in &aggregate.budgets {
                self.record_cost_budget(&scope, budget, &mut windows, &mut messages);
            }
        }
        for provider in &report.providers {
            for budget in &provider.budgets {
                self.record_cost_budget(&provider.provider, budget, &mut windows, &mut messages);
            }
            for status in &provider.quota_budgets {
                let key = QuotaBudgetKey {
                    provider: provider.provider.clone(),
                    account: status.account_id.clone(),
                    period: status.period.name(),
                    window: status.window,
                    scope: status.scope.clone(),
                    kind: status.kind.clone(),
                    reset: status.resets_at,
                };
                let signal = (
                    status.health,
                    status.evidence,
                    status.reached_threshold_percent,
                );
                if status.health != BudgetHealth::Ok && self.quotas.get(&key) != Some(&signal) {
                    let threshold = status
                        .reached_threshold_percent
                        .map_or_else(String::new, |value| {
                            format!("; {value}% budget alert reached")
                        });
                    messages.push(format!(
                        "[budget] {} {}{threshold}",
                        safe_line(&provider.provider),
                        crate::cli::budget::quota_summary(status, false),
                    ));
                }
                quotas.insert(key, signal);
            }
            if !provider.unsupported_limits.is_empty() {
                if self.unsupported.get(&provider.provider) != Some(&provider.unsupported_limits) {
                    messages.push(format!(
                        "[budget] {}: {} limits cannot be evaluated as dollar spending; coverage is unknown; run caut budget for details",
                        safe_line(&provider.provider),
                        safe_line(&provider.unsupported_limits.join(", "))
                    ));
                }
                unsupported.insert(
                    provider.provider.clone(),
                    provider.unsupported_limits.clone(),
                );
            }
        }
        // Prune old periods and removed budgets. Recovery below a threshold
        // records the healthy state so another crossing can alert again.
        self.windows = windows;
        self.quotas = quotas;
        self.unsupported = unsupported;
        messages
    }

    fn record_cost_budget(
        &self,
        scope: &str,
        budget: &CostBudgetStatus,
        windows: &mut BTreeMap<BudgetWindowKey, BudgetSignal>,
        messages: &mut Vec<String>,
    ) {
        let key = (
            scope.to_string(),
            budget.window.period.name(),
            budget.window.start_inclusive.with_timezone(&Utc),
        );
        let signal = BudgetSignal::from_status(budget);
        if signal.needs_attention() && self.windows.get(&key) != Some(&signal) {
            messages.push(budget_message(scope, budget, signal));
        }
        windows.insert(key, signal);
    }
}

fn budget_message(provider: &str, budget: &CostBudgetStatus, signal: BudgetSignal) -> String {
    let condition = match signal.health {
        BudgetHealth::Exceeded => "budget exceeded".to_string(),
        BudgetHealth::Warning => signal.threshold.map_or_else(
            || "budget warning".to_string(),
            |threshold| format!("{threshold}% threshold reached"),
        ),
        BudgetHealth::Unknown => "spending unknown".to_string(),
        BudgetHealth::Ok | BudgetHealth::Unconfigured => "budget status".to_string(),
    };
    let amount = if signal.coverage_complete {
        format!("USD {:.4}", budget.known_cost_usd)
    } else {
        format!(
            "at least USD {:.4} (coverage incomplete)",
            budget.known_cost_usd
        )
    };
    format!(
        "[budget] {} {} local cost: {condition}; {amount} / USD {:.2}; resets {}; run caut budget for details",
        safe_line(provider),
        budget.window.period.name(),
        budget.limit_usd,
        budget.window.resets_at.to_rfc3339()
    )
}

fn safe_line(value: &str) -> String {
    let mut result = String::new();
    for character in value.chars() {
        if character.is_control() {
            result.extend(character.escape_default());
        } else {
            result.push(character);
        }
    }
    result
}

fn budget_config_path() -> PathBuf {
    // Match caut budget's path precedence. An empty override is ignored there.
    let explicit = std::env::var_os("CAUT_BUDGETS")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    explicit.unwrap_or_else(|| AppPaths::new().config.join("budgets.toml"))
}

/// Cached checks have the same representation in the daemon and direct TUI.
#[derive(Debug, Default, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum MonitoredBudget {
    #[default]
    Disabled,
    Starting,
    Ready {
        checked_at: DateTime<Utc>,
        check_passes: bool,
        report: Box<BudgetReport>,
    },
    Failed {
        checked_at: DateTime<Utc>,
        error: String,
    },
}

impl MonitoredBudget {
    fn from_check(result: Result<BudgetReport>) -> Self {
        let checked_at = Utc::now();
        match result {
            Ok(report) => Self::Ready {
                checked_at,
                check_passes: report.check_passes(),
                report: Box::new(report),
            },
            Err(error) => Self::Failed {
                checked_at,
                error: error.to_string(),
            },
        }
    }

    pub(crate) fn summary(&self) -> Option<String> {
        match self {
            Self::Disabled => None,
            Self::Starting => Some("Budgets: checking current configuration".into()),
            Self::Ready {
                report,
                check_passes,
                ..
            } => Some(format!(
                "Budgets: {} | check {} | API-rate estimates; caut budget for details",
                report.health.name(),
                if *check_passes {
                    "passes"
                } else {
                    "does not pass"
                },
            )),
            Self::Failed { error, .. } => Some(format!(
                "Budgets: unavailable; spending is unknown | {}",
                safe_line(error),
            )),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BudgetRevision {
    Missing,
    Source(String),
    Failed(String),
}

impl BudgetRevision {
    fn read(path: &Path) -> Self {
        let result = (|| -> std::io::Result<String> {
            // Bound allocation and reject devices/directories before opening.
            // Content comparison also catches replacements with identical mtimes.
            let metadata = std::fs::metadata(path)?;
            if !metadata.is_file() || metadata.len() > MAX_BUDGET_CONFIG_BYTES {
                return Err(std::io::Error::other(
                    "budget configuration must be a regular file of at most 1 MiB",
                ));
            }
            let mut source = String::new();
            std::fs::File::open(path)?
                .take(MAX_BUDGET_CONFIG_BYTES + 1)
                .read_to_string(&mut source)?;
            if source.len() as u64 > MAX_BUDGET_CONFIG_BYTES {
                return Err(std::io::Error::other("budget configuration exceeds 1 MiB"));
            }
            Ok(source)
        })();
        match result {
            Ok(source) => Self::Source(source),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(error) => Self::Failed(format!(
                "Cannot read budget configuration {}: {error}",
                path.display(),
            )),
        }
    }
}

/// One running scan/persistence job retains its slot across reconfiguration.
/// Configuration polling continues while that job finishes; obsolete results
/// never replace current status or enter the notification delivery queues.
struct BudgetTracking {
    path: PathBuf,
    revision: Option<BudgetRevision>,
    generation: Arc<AtomicU64>,
    configuration: Option<BudgetConfiguration>,
    next_check: Instant,
    reload_interval: Duration,
    updates: watch::Sender<Arc<MonitoredBudget>>,
    alerts: BudgetAlerts,
    terminal_messages: bool,
}

impl BudgetTracking {
    fn new(
        path: PathBuf,
        updates: watch::Sender<Arc<MonitoredBudget>>,
        terminal_messages: bool,
    ) -> Self {
        Self {
            path,
            revision: None,
            generation: Arc::new(AtomicU64::new(0)),
            configuration: None,
            next_check: Instant::now(),
            reload_interval: BUDGET_RELOAD_INTERVAL,
            updates,
            alerts: BudgetAlerts::default(),
            terminal_messages,
        }
    }

    fn refresh_configuration(&mut self) {
        let revision = BudgetRevision::read(&self.path);
        if self.revision.as_ref() == Some(&revision) {
            return;
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.next_check = Instant::now();
        self.configuration = None;
        self.alerts = BudgetAlerts::default();
        let state = match &revision {
            BudgetRevision::Missing => MonitoredBudget::Disabled,
            BudgetRevision::Failed(error) => MonitoredBudget::Failed {
                checked_at: Utc::now(),
                error: error.clone(),
            },
            BudgetRevision::Source(source) => match BudgetConfiguration::parse(source) {
                Ok(configuration) => {
                    self.configuration = Some(configuration);
                    MonitoredBudget::Starting
                }
                Err(error) => MonitoredBudget::from_check(Err(error)),
            },
        };
        self.revision = Some(revision);
        self.publish(state);
    }

    fn publish(&mut self, state: MonitoredBudget) {
        let messages = match &state {
            MonitoredBudget::Ready { report, .. } => self.alerts.record_report(report),
            MonitoredBudget::Failed { error, .. } => self.alerts.record_failure(error),
            MonitoredBudget::Disabled | MonitoredBudget::Starting => Vec::new(),
        };
        if self.terminal_messages {
            for message in messages {
                eprintln!("{message}");
            }
        }
        self.updates.send_replace(Arc::new(state));
    }

    async fn finish<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        let generation = self.generation.load(Ordering::SeqCst);
        self.refresh_configuration();
        if generation != self.generation.load(Ordering::SeqCst) {
            return None;
        }
        tokio::pin!(work);
        let mut reload =
            tokio::time::interval_at(Instant::now() + self.reload_interval, self.reload_interval);
        reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = reload.tick() => self.refresh_configuration(),
                result = &mut work => {
                    // Cover a file change between the last tick and completion.
                    self.refresh_configuration();
                    return (generation == self.generation.load(Ordering::SeqCst)).then_some(result);
                }
            }
        }
    }
}

/// Owns the shared budget lifecycle; dropping a view stops future work without
/// waiting for an already-running native scan or SQLite transaction.
pub(crate) struct BudgetMonitor {
    updates: watch::Receiver<Arc<MonitoredBudget>>,
    task: tokio::task::JoinHandle<()>,
}

impl BudgetMonitor {
    pub(crate) fn start(
        origin: AlertOrigin,
        delivery: BudgetAlertDelivery,
        notifications_enabled: bool,
        terminal_messages: bool,
    ) -> Self {
        let (updates, receiver) = watch::channel(Arc::new(MonitoredBudget::Disabled));
        let path = budget_config_path();
        let mut tracking = BudgetTracking::new(path.clone(), updates, terminal_messages);
        tracking.refresh_configuration();
        let notifications = BudgetNotifications::new(notifications_enabled, path, origin, delivery);
        let task = tokio::spawn(monitor_budgets(tracking, notifications));
        Self {
            updates: receiver,
            task,
        }
    }

    pub(crate) fn status(&self) -> Arc<MonitoredBudget> {
        Arc::clone(&self.updates.borrow())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<MonitoredBudget>> {
        self.updates.clone()
    }
}

impl Drop for BudgetMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run_budget_work<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // A running spawn_blocking task cannot be cancelled and keeps Tokio's
    // shutdown waiting. A detached local scan lets Ctrl+C return promptly.
    // Retaining its receiver prevents any overlapping cost scan.
    let _worker = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .map_err(|error| CautError::Config(format!("Cannot start {name}: {error}")))?;
    receiver
        .await
        .map_err(|_| CautError::Config(format!("{name} ended without a result")))?
}

/// External delivery follows a committed detection. Terminal status remains
/// available if persistence is unavailable, while later scans retry storage.
struct BudgetNotifications {
    enabled: bool,
    history_path: PathBuf,
    budget_path: PathBuf,
    origin: AlertOrigin,
    monitor: Option<BudgetAlertMonitor>,
    delivery: BudgetAlertDelivery,
    failure: Option<String>,
}

impl BudgetNotifications {
    fn new(
        enabled: bool,
        budget_path: PathBuf,
        origin: AlertOrigin,
        delivery: BudgetAlertDelivery,
    ) -> Self {
        Self {
            enabled,
            history_path: AppPaths::new().history_db_file(),
            budget_path,
            origin,
            monitor: None,
            delivery,
            failure: None,
        }
    }

    async fn observe(
        &mut self,
        report: &BudgetReport,
        is_current: impl Fn() -> bool + Send + 'static,
    ) -> Result<Vec<BudgetAlert>> {
        // SQLite writer contention must not block HTTP acceptance or Ctrl+C.
        // Keep one persistence worker at a time, without a runtime-owned thread
        // that would hold shutdown open after its receiver is dropped.
        let monitor = self.monitor.take();
        let history_path = self.history_path.clone();
        let budget_path = self.budget_path.clone();
        let origin = self.origin;
        let observation = report.clone();
        let (monitor, alerts) = run_budget_work("caut-budget-alerts", move || {
            let monitor = match monitor {
                Some(monitor) => monitor,
                None => BudgetAlertMonitor::open(&history_path, &budget_path, origin)?,
            };
            let alerts = monitor.observe_if_current(&observation, is_current)?;
            Ok((monitor, alerts))
        })
        .await?;
        self.monitor = Some(monitor);
        Ok(alerts)
    }

    fn publish(&mut self, result: Result<Vec<BudgetAlert>>, report: &BudgetReport) {
        match result {
            Ok(alerts) => {
                if self.failure.take().is_some() {
                    tracing::info!("Budget alert persistence restored");
                }
                self.delivery.submit(&alerts, report);
            }
            Err(error) => {
                let message = error.to_string();
                if self.failure.as_deref() != Some(&message) {
                    tracing::warn!(
                        "Budget alert history unavailable; external alerts withheld until storage recovers: {message}"
                    );
                    self.failure = Some(message);
                }
                self.monitor = None;
            }
        }
    }
}

/// File discovery is independent of the scan cadence, including when no budget
/// existed at startup. A changed valid configuration is evaluated immediately
/// after the previous native job actually finishes.
async fn monitor_budgets(mut tracking: BudgetTracking, mut notifications: BudgetNotifications) {
    loop {
        tracking.refresh_configuration();
        if Instant::now() >= tracking.next_check
            && let Some(configuration) = tracking.configuration.clone()
        {
            let path = tracking.path.clone();
            let work = run_budget_work("caut-budget-watch", move || {
                evaluate_budget_configuration(&path, &configuration, true, None, Utc::now())
            });
            let Some(result) = tracking.finish(work).await else {
                continue;
            };
            let state = MonitoredBudget::from_check(result);
            let report = match &state {
                MonitoredBudget::Ready { report, .. } if notifications.enabled => {
                    Some(report.clone())
                }
                _ => None,
            };
            if let Some(report) = report {
                let generation = Arc::clone(&tracking.generation);
                let expected = generation.load(Ordering::SeqCst);
                let work = notifications.observe(&report, move || {
                    generation.load(Ordering::SeqCst) == expected
                });
                let Some(result) = tracking.finish(work).await else {
                    continue;
                };
                notifications.publish(result, &report);
            }
            tracking.publish(state);
            tracking.next_check = Instant::now() + BUDGET_CHECK_INTERVAL;
        }
        sleep(tracking.reload_interval).await;
    }
}

fn collection_messages(previous: &mut Vec<String>, current: Vec<String>) -> Vec<String> {
    let messages = if current.is_empty() && !previous.is_empty() {
        vec!["[receipts] Local receipt capture warnings cleared".into()]
    } else {
        current
            .iter()
            .filter(|warning| !previous.contains(warning))
            .map(|warning| format!("[receipts] {warning}"))
            .collect()
    };
    *previous = current;
    messages
}

/// Run watch mode for the usage command.
///
/// # Errors
/// Returns an error if rendering encounters an I/O or serialization error.
/// Provider and budget failures are reported while watching continues.
pub async fn run_watch(
    args: &UsageArgs,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
    interval_duration: Duration,
) -> Result<()> {
    let config = super::rotation::automatic::monitor_config(args)?;
    let mut state = WatchState::new();

    // Offline observation must not create or extend the receipt archive.
    let collection = (!args.offline).then(|| {
        let args = args.clone();
        CollectionMonitor::start(interval_duration, move || resolve_usage_providers(&args))
    });
    let mut collection_updates = collection.as_ref().map(CollectionMonitor::subscribe);
    let mut collection_warnings = Vec::new();
    if let Some(collection) = &collection {
        for message in collection_messages(&mut collection_warnings, collection.health().warnings())
        {
            eprintln!("{message}");
        }
    }

    let notifications_enabled = config.notifications.enabled;
    let mut quota_alerts = (!args.offline && notifications_enabled)
        .then(|| {
            QuotaAlertMonitor::start(QuotaAlerts::persistent(
                config.notifications,
                AlertOrigin::Watch,
            ))
        })
        .transpose()?;
    let _budget_monitor = (!args.offline).then(|| {
        BudgetMonitor::start(
            AlertOrigin::Watch,
            quota_alerts.as_ref().map_or_else(
                || QuotaAlerts::new(QuotaAlertConfig::default()).budget_delivery(),
                QuotaAlertMonitor::budget_delivery,
            ),
            notifications_enabled,
            true,
        )
    });

    let mut poller = UsagePoller::start(
        args.clone(),
        interval_duration,
        quota_alerts.as_ref().map(QuotaAlertMonitor::sink),
    );

    // Ctrl+C handler for clean shutdown.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(());
    });

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => {
                // Do not wait for the detached cost scan or in-flight API fetch.
                render_final_snapshot(&state, format, pretty, no_color)?;
                break;
            }
            results = poller.changed() => {
                let mut results = results?;
                results.apply_credit_visibility(args, format);
                state.update(Ok(results));
                render_watch_frame(&state, format, pretty, no_color)?;
            }
            alerts = async {
                match &mut quota_alerts {
                    Some(monitor) => monitor.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                for alert in alerts? {
                    eprintln!("{}", alert.message());
                }
            }
            () = async {
                if let Some(updates) = &mut collection_updates {
                    let _ = updates.changed().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(collection) = &collection {
                    for message in collection_messages(
                        &mut collection_warnings, collection.health().warnings(),
                    ) {
                        eprintln!("{message}");
                    }
                }
            }
        }
    }

    Ok(())
}

fn render_watch_frame(
    state: &WatchState,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    if let Some(payloads) = &state.last_results {
        let results = UsageResults {
            payloads: payloads.clone(),
            errors: state.last_errors.clone(),
        };
        render_usage_results(&results, format, pretty, no_color)?;
    }

    if let Some(err) = &state.last_error {
        eprintln!("Error: {err}");
    }

    Ok(())
}

fn render_final_snapshot(
    state: &WatchState,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    render_watch_frame(state, format, pretty, no_color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::budget_status::{
        BUDGET_NOTE, BudgetPeriod, BudgetSettings, CostPeriod, ProviderBudgetStatus,
    };
    use crate::core::budgets::BudgetPriority;
    use crate::test_utils::make_test_provider_payload;

    #[test]
    fn collection_warnings_report_new_failures_and_recovery_without_repeating() {
        let mut previous = Vec::new();
        let failed = vec!["claude receipt capture: history storage is unavailable".into()];
        assert_eq!(collection_messages(&mut previous, failed.clone()).len(), 1);
        assert_eq!(
            collection_messages(&mut previous, failed.clone()),
            Vec::<String>::new()
        );
        let mut partial = failed.clone();
        partial.push("gemini receipt capture: some local usage could not be verified".into());
        let additional = collection_messages(&mut previous, partial);
        assert_eq!(additional.len(), 1);
        assert!(additional[0].contains("gemini"));
        assert_eq!(
            collection_messages(&mut previous, failed),
            Vec::<String>::new()
        );
        assert_eq!(
            collection_messages(&mut previous, Vec::new()),
            ["[receipts] Local receipt capture warnings cleared"]
        );
        assert_eq!(
            collection_messages(&mut previous, Vec::new()),
            Vec::<String>::new()
        );
    }

    fn budget(
        start: &str,
        health: BudgetHealth,
        threshold: Option<u8>,
        complete: bool,
        cost: f64,
    ) -> CostBudgetStatus {
        let start = DateTime::parse_from_rfc3339(start).unwrap();
        CostBudgetStatus {
            window: BudgetPeriod {
                period: CostPeriod::Daily,
                start_inclusive: start,
                resets_at: start + chrono::Duration::days(1),
            },
            limit_usd: 100.0,
            limit_source: BudgetPriority::Global,
            known_cost_usd: cost,
            spent_usd: complete.then_some(cost),
            remaining_usd: complete.then_some((100.0 - cost).max(0.0)),
            percent_used: complete.then_some(cost),
            known_percent_used: Some(cost),
            health,
            coverage_complete: complete,
            priced_responses: 1,
            unpriced_responses: usize::from(!complete),
            unpriced_models: Vec::new(),
            reached_threshold_percent: threshold,
            next_alert_percent: None,
            next_alert_cost_usd: None,
            remaining_to_next_alert_usd: None,
            forecast: None,
        }
    }

    fn report(budgets: Vec<CostBudgetStatus>) -> BudgetReport {
        let health = budgets
            .first()
            .map_or(BudgetHealth::Unconfigured, |b| b.health);
        let now = Utc::now();
        BudgetReport {
            schema_version: "caut.v1",
            command: "budget",
            generated_at: now,
            config_path: "budgets.toml".to_string(),
            configuration_present: true,
            settings: BudgetSettings::default(),
            health,
            providers: vec![ProviderBudgetStatus {
                provider: "claude".to_string(),
                health,
                source: "localResponseLogs",
                observed_through_exclusive: now,
                log_files: 1,
                undated_responses: 0,
                budgets,
                quota_budgets: Vec::new(),
                unsupported_limits: Vec::new(),
                issues: Vec::new(),
            }],
            aggregate: None,
            note: BUDGET_NOTE,
        }
    }

    #[tokio::test]
    async fn budget_storage_contention_keeps_the_async_owner_responsive() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("budgets.toml");
        let history_path = temp.path().join("history.sqlite");
        std::fs::write(&config_path, "[claude]\ndaily_cost_usd = 100\n").unwrap();
        let config = QuotaAlertConfig {
            enabled: true,
            ..QuotaAlertConfig::default()
        };
        let delivery = QuotaAlerts::new(config.clone()).budget_delivery();
        let mut notifications = BudgetNotifications::new(
            config.enabled,
            config_path.clone(),
            AlertOrigin::Watch,
            delivery,
        );
        notifications.history_path.clone_from(&history_path);
        notifications.monitor = Some(
            BudgetAlertMonitor::open(&history_path, &config_path, AlertOrigin::Watch).unwrap(),
        );
        let connection = rusqlite::Connection::open(&history_path).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut observation = report(vec![budget(
            "2026-12-04T00:00:00Z",
            BudgetHealth::Warning,
            Some(75),
            true,
            80.0,
        )]);
        observation.generated_at = "2026-12-04T12:00:00Z".parse().unwrap();
        observation.config_path = config_path.display().to_string();
        let started = std::time::Instant::now();
        {
            let pending = notifications.observe(&observation, || true);
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("storage should still be waiting for the writer"),
                () = sleep(Duration::from_millis(30)) => {}
            }
            assert!(started.elapsed() < Duration::from_secs(1));
            connection.execute_batch("ROLLBACK").unwrap();
            tokio::time::timeout(Duration::from_secs(5), pending)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(notifications.failure.is_none());
        let count: i64 = connection
            .query_row("SELECT count(*) FROM budget_alert_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn aggregate_alerts_track_coverage_membership_and_period_transitions() {
        use crate::core::budget_status::AggregateBudgetStatus;

        let mut alerts = BudgetAlerts::default();
        let mut current = report(Vec::new());
        current.aggregate = Some(AggregateBudgetStatus {
            providers: vec!["claude".into(), "codex".into()],
            health: BudgetHealth::Warning,
            source: "localResponseLogs",
            observed_through_exclusive: Utc::now(),
            log_files: 2,
            undated_responses: 0,
            budgets: vec![budget(
                "2026-11-30T00:00:00Z",
                BudgetHealth::Warning,
                Some(50),
                true,
                55.0,
            )],
            issues: Vec::new(),
        });
        let first = alerts.record_report(&current);
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("aggregate (claude + codex)"));
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());

        let aggregate = current.aggregate.as_mut().unwrap();
        aggregate.budgets[0].coverage_complete = false;
        aggregate.budgets[0].spent_usd = None;
        let partial = alerts.record_report(&current);
        assert_eq!(partial.len(), 1);
        assert!(partial[0].contains("incomplete"));
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());

        current.aggregate.as_mut().unwrap().providers = vec!["claude".into()];
        let changed_members = alerts.record_report(&current);
        assert_eq!(changed_members.len(), 1);
        assert!(changed_members[0].contains("aggregate (claude)"));

        current.aggregate.as_mut().unwrap().budgets[0] = budget(
            "2026-12-01T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        );
        assert_eq!(alerts.record_report(&current).len(), 1);
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
    }

    #[test]
    fn budget_alerts_suppress_repeated_polls_but_emit_threshold_escalations() {
        let mut alerts = BudgetAlerts::default();
        let mut current = budget(
            "2026-11-30T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        );
        let initial = alerts.record_report(&report(vec![current.clone()]));
        assert_eq!(initial.len(), 1);
        assert!(initial[0].contains("50% threshold reached"));

        current.known_cost_usd = 60.0;
        current.spent_usd = Some(60.0);
        assert_eq!(
            alerts.record_report(&report(vec![current.clone()])),
            Vec::<String>::new()
        );

        current.health = BudgetHealth::Warning;
        current.reached_threshold_percent = Some(75);
        current.known_cost_usd = 80.0;
        assert_eq!(
            alerts.record_report(&report(vec![current.clone()])).len(),
            1
        );

        current.health = BudgetHealth::Exceeded;
        current.reached_threshold_percent = Some(90);
        current.known_cost_usd = 110.0;
        let exceeded = alerts.record_report(&report(vec![current.clone()]));
        assert_eq!(exceeded.len(), 1);
        assert!(exceeded[0].contains("budget exceeded"));
        current.known_cost_usd = 120.0;
        assert_eq!(
            alerts.record_report(&report(vec![current])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn recovery_and_new_calendar_periods_rearm_alerts() {
        let mut alerts = BudgetAlerts::default();
        let warning = budget(
            "2026-11-30T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        );
        assert_eq!(
            alerts.record_report(&report(vec![warning.clone()])).len(),
            1
        );
        let recovered = budget("2026-11-30T00:00:00Z", BudgetHealth::Ok, None, true, 20.0);
        assert_eq!(
            alerts.record_report(&report(vec![recovered])),
            Vec::<String>::new()
        );
        assert_eq!(alerts.record_report(&report(vec![warning])).len(), 1);

        let next_day = budget(
            "2026-12-01T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        );
        assert_eq!(
            alerts.record_report(&report(vec![next_day.clone()])).len(),
            1
        );
        assert_eq!(
            alerts.record_report(&report(vec![next_day])),
            Vec::<String>::new()
        );
        assert_eq!(alerts.windows.len(), 1);
    }

    #[test]
    fn incomplete_coverage_is_unknown_but_known_thresholds_and_excess_still_alert() {
        let mut alerts = BudgetAlerts::default();
        let start = "2026-11-30T00:00:00Z";
        let unknown = budget(start, BudgetHealth::Unknown, None, false, 0.0);
        let messages = alerts.record_report(&report(vec![unknown]));
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("spending unknown"));
        assert!(messages[0].contains("at least USD"));
        assert!(messages[0].contains("coverage incomplete"));

        let unknown = budget(start, BudgetHealth::Unknown, None, false, 20.0);
        assert_eq!(
            alerts.record_report(&report(vec![unknown])),
            Vec::<String>::new()
        );
        let warning = budget(start, BudgetHealth::Warning, Some(50), false, 55.0);
        let messages = alerts.record_report(&report(vec![warning]));
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("50% threshold reached"));
        assert!(messages[0].contains("coverage incomplete"));

        let exceeded = budget(start, BudgetHealth::Exceeded, Some(90), false, 110.0);
        let messages = alerts.record_report(&report(vec![exceeded]));
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("budget exceeded"));
        assert!(messages[0].contains("at least USD 110.0000"));

        let complete = budget(start, BudgetHealth::Exceeded, Some(90), true, 110.0);
        let messages = alerts.record_report(&report(vec![complete.clone()]));
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].contains("coverage incomplete"));
        assert_eq!(
            alerts.record_report(&report(vec![complete])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn provider_and_period_kind_are_part_of_each_alert_identity() {
        let daily = budget(
            "2026-11-30T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        );
        let mut weekly = daily.clone();
        weekly.window.period = CostPeriod::Weekly;
        weekly.window.resets_at = weekly.window.start_inclusive + chrono::Duration::days(7);
        let mut current = report(vec![daily, weekly]);
        let mut codex = current.providers[0].clone();
        codex.provider = "codex".to_string();
        current.providers.push(codex);
        let mut alerts = BudgetAlerts::default();
        assert_eq!(alerts.record_report(&current).len(), 4);
        assert_eq!(alerts.windows.len(), 4);
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
    }

    #[test]
    fn quota_budget_alerts_keep_accounts_and_thresholds_separate() {
        use crate::core::budget_status::{QuotaBudgetStatus, QuotaEvidence};
        use crate::core::budgets::BudgetPriority;

        let quota = QuotaBudgetStatus {
            period: CostPeriod::Weekly,
            limit_percent: 80.0,
            limit_source: BudgetPriority::Global,
            account_id: Some("account-a".into()),
            account_label: Some("work".into()),
            source: Some("oauth".into()),
            observed_at: Some(Utc::now()),
            window_minutes: 10_080,
            window: Some("secondary"),
            scope: None,
            kind: None,
            resets_at: None,
            observed_used_percent: Some(60.0),
            reached_threshold_percent: Some(75),
            evidence: QuotaEvidence::Current,
            health: BudgetHealth::Warning,
        };
        let mut second = quota.clone();
        second.account_id = Some("account-b".into());
        let mut current = report(Vec::new());
        current.providers[0].quota_budgets = vec![quota, second];
        let mut alerts = BudgetAlerts::default();
        let warnings = alerts.record_report(&current);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("account-a"));
        assert!(warnings[1].contains("account-b"));
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
        let first = &mut current.providers[0].quota_budgets[0];
        first.evidence = QuotaEvidence::Stale;
        first.health = BudgetHealth::Unknown;
        let warnings = alerts.record_report(&current);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("observation is stale"));
    }

    #[test]
    fn missing_or_broken_config_warns_once_and_recovery_rearms_observation() {
        let mut alerts = BudgetAlerts::default();
        let mut missing = report(Vec::new());
        missing.configuration_present = false;
        missing.config_path = "missing.toml".to_string();
        let messages = alerts.record_report(&missing);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("does not exist"));
        assert!(messages[0].contains("spending is unknown"));
        assert_eq!(alerts.record_report(&missing), Vec::<String>::new());

        assert_eq!(alerts.record_failure("invalid configuration").len(), 1);
        assert_eq!(
            alerts.record_failure("invalid configuration"),
            Vec::<String>::new()
        );
        let warning = report(vec![budget(
            "2026-11-30T00:00:00Z",
            BudgetHealth::Warning,
            Some(50),
            true,
            55.0,
        )]);
        assert_eq!(alerts.record_report(&warning).len(), 1);
        assert_eq!(alerts.record_report(&warning), Vec::<String>::new());
        assert_eq!(alerts.record_failure("invalid configuration").len(), 1);
        assert_eq!(alerts.record_report(&warning).len(), 1);
    }

    #[test]
    fn unconfigured_reports_are_quiet_and_unsupported_limits_remain_unknown() {
        let mut alerts = BudgetAlerts::default();
        let mut current = report(Vec::new());
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
        current.providers[0].unsupported_limits = vec!["daily_credits".to_string()];
        let messages = alerts.record_report(&current);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("coverage is unknown"));
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
        current.providers[0].unsupported_limits.clear();
        assert_eq!(alerts.record_report(&current), Vec::<String>::new());
        current.providers[0].unsupported_limits = vec!["daily_credits".to_string()];
        assert_eq!(alerts.record_report(&current).len(), 1);
    }

    #[test]
    fn budget_file_discovery_rejects_invalid_and_oversized_files_without_stale_health() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("budgets.toml");
        let (updates, observed) = watch::channel(Arc::new(MonitoredBudget::Disabled));
        let mut tracking = BudgetTracking::new(path.clone(), updates, false);
        tracking.refresh_configuration();
        assert!(matches!(
            observed.borrow().as_ref(),
            MonitoredBudget::Disabled
        ));
        assert!(tracking.configuration.is_none());
        assert!(tracking.alerts.failure.is_none());

        std::fs::write(&path, "[claude]\ndaily_cost_usd = 10\n").unwrap();
        tracking.refresh_configuration();
        assert!(matches!(
            observed.borrow().as_ref(),
            MonitoredBudget::Starting
        ));
        assert!(tracking.configuration.is_some());
        tracking.publish(MonitoredBudget::from_check(Ok(report(Vec::new()))));

        std::fs::write(&path, "[claude]\ndaily_cost_usd = -1\n").unwrap();
        tracking.refresh_configuration();
        assert!(matches!(
            observed.borrow().as_ref(),
            MonitoredBudget::Failed { .. }
        ));
        assert!(tracking.configuration.is_none());

        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BUDGET_CONFIG_BYTES + 1)
            .unwrap();
        tracking.refresh_configuration();
        let oversized = observed.borrow();
        assert!(
            matches!(oversized.as_ref(), MonitoredBudget::Failed { error, .. } if error.contains("1 MiB"))
        );
        drop(oversized);

        std::fs::rename(&path, temp.path().join("removed.toml")).unwrap();
        tracking.refresh_configuration();
        assert!(matches!(
            observed.borrow().as_ref(),
            MonitoredBudget::Disabled
        ));
        assert!(tracking.alerts.failure.is_none());
    }

    async fn wait_budget_state(
        updates: &mut watch::Receiver<Arc<MonitoredBudget>>,
        accept: impl Fn(&MonitoredBudget) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if accept(&updates.borrow_and_update()) {
                    return;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("budget configuration must remain observable while native work is blocked");
    }

    #[tokio::test]
    async fn obsolete_budget_work_is_drained_through_removal_and_same_content_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("budgets.toml");
        let original = "[claude]\ndaily_cost_usd = 10\n";
        std::fs::write(&path, original).unwrap();
        let (updates, mut observed) = watch::channel(Arc::new(MonitoredBudget::Disabled));
        let mut tracking = BudgetTracking::new(path.clone(), updates, false);
        tracking.reload_interval = Duration::from_millis(10);
        tracking.refresh_configuration();
        let (started, begun) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let running = tokio::spawn(async move {
            let result = tracking
                .finish(run_budget_work("blocked-budget-test", move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = started.send(());
                    released.recv().unwrap();
                    Ok(42)
                }))
                .await;
            (tracking, result)
        });
        begun.await.unwrap();
        std::fs::write(&path, "not valid TOML").unwrap();
        wait_budget_state(&mut observed, |state| {
            matches!(state, MonitoredBudget::Failed { .. })
        })
        .await;
        assert!(!running.is_finished());
        std::fs::rename(&path, temp.path().join("removed.toml")).unwrap();
        wait_budget_state(&mut observed, |state| {
            matches!(state, MonitoredBudget::Disabled)
        })
        .await;
        std::fs::write(&path, original).unwrap();
        wait_budget_state(&mut observed, |state| {
            matches!(state, MonitoredBudget::Starting)
        })
        .await;
        assert!(
            !running.is_finished(),
            "configuration edits cannot release an occupied worker"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        let (mut tracking, result) = tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        assert!(
            result.is_none(),
            "restoring old file contents cannot revive its obsolete job"
        );
        assert!(matches!(
            observed.borrow().as_ref(),
            MonitoredBudget::Starting
        ));
        let count = Arc::clone(&calls);
        let current = tracking
            .finish(run_budget_work("current-budget-test", move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(99)
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current, 99);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retired_budget_configuration_does_not_start_queued_native_work() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("budgets.toml");
        std::fs::write(&path, "[claude]\ndaily_cost_usd = 10\n").unwrap();
        let (updates, _) = watch::channel(Arc::new(MonitoredBudget::Disabled));
        let mut tracking = BudgetTracking::new(path.clone(), updates, false);
        tracking.refresh_configuration();
        std::fs::rename(&path, temp.path().join("removed.toml")).unwrap();
        let result: Option<()> = tracking
            .finish(async { panic!("retired work must never be polled") })
            .await;
        assert!(result.is_none());
        assert!(tracking.configuration.is_none());
    }

    #[test]
    fn budget_messages_keep_control_characters_out_of_terminal_output() {
        let mut alerts = BudgetAlerts::default();
        let messages = alerts.record_failure("bad\npath\u{1b}[31m");
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].contains('\n'));
        assert!(!messages[0].contains('\u{1b}'));
        assert!(messages[0].contains("\\n"));
    }

    #[test]
    fn watch_state_updates_on_success() {
        let mut state = WatchState::new();
        let results = UsageResults {
            payloads: vec![make_test_provider_payload("codex", "cli")],
            errors: vec!["codex: warning".to_string()],
        };

        state.update(Ok(results));

        assert_eq!(state.fetch_count, 1);
        assert_eq!(state.error_count, 1);
        assert!(matches!(
            state.last_error,
            Some(CautError::PartialFailure { failed: 1 })
        ));
        assert!(state.last_fetch_at.is_some());
        assert_eq!(state.last_results.as_ref().unwrap().len(), 1);
        assert_eq!(state.last_errors.len(), 1);
    }

    #[test]
    fn watch_state_preserves_results_on_error() {
        let mut state = WatchState::new();
        let mut payload = make_test_provider_payload("codex", "cli");
        payload.forecasts =
            crate::core::prediction::forecast_payload(&payload, None, &[], Utc::now());
        assert!(payload.forecasts.is_some());
        let observed_at = payload.usage.updated_at;
        let results = UsageResults {
            payloads: vec![payload],
            errors: Vec::new(),
        };

        state.update(Ok(results));
        let before_len = state.last_results.as_ref().map_or(0, std::vec::Vec::len);

        state.update(Err(CautError::Config("boom".to_string())));

        assert_eq!(state.fetch_count, 2);
        assert_eq!(state.error_count, 1);
        assert!(state.last_error.is_some());
        assert_eq!(
            state.last_results.as_ref().map(std::vec::Vec::len),
            Some(before_len)
        );
        let retained = &state.last_results.as_ref().unwrap()[0];
        assert!(retained.forecasts.is_none());
        assert_eq!(retained.cache.as_ref().unwrap().cached_at, observed_at);
        assert_eq!(state.last_errors, vec!["configuration error: boom"]);
    }
}
