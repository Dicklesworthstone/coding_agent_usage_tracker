//! Watch mode support for the usage command.
//!
//! Provides the core loop and state management for continuous updates.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use tokio::time::{Duration, MissedTickBehavior, interval, sleep};

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::cli::polling::UsagePoller;
use crate::cli::usage::{UsageResults, render_usage_results, resolve_usage_providers};
use crate::core::budget_alerts::BudgetAlertMonitor;
use crate::core::budget_status::{
    BudgetHealth, BudgetReport, CostBudgetStatus, build_budget_report,
};
use crate::core::local_collection::CollectionMonitor;
use crate::core::models::UsageCacheInfo;
use crate::core::quota_alerts::{AlertOrigin, BudgetAlertDelivery, QuotaAlertConfig, QuotaAlerts};
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

/// Cost scans are independent of the provider refresh interval and never overlap.
const BUDGET_CHECK_INTERVAL: Duration = Duration::from_secs(60);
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

pub(super) fn budget_config_path() -> Option<PathBuf> {
    // Match caut budget's path precedence. An empty override is ignored there.
    let explicit = std::env::var_os("CAUT_BUDGETS")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    configured_budget_path(explicit, AppPaths::new().config.join("budgets.toml"))
}

fn configured_budget_path(explicit: Option<PathBuf>, default: PathBuf) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path);
    }
    match default.try_exists() {
        Ok(false) => None,
        // An unreadable configured path must produce a visible warning.
        Ok(true) | Err(_) => Some(default),
    }
}

async fn check_budget(path: PathBuf) -> Result<BudgetReport> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // A running spawn_blocking task cannot be cancelled and keeps Tokio's
    // shutdown waiting. A detached local scan lets Ctrl+C return promptly.
    // Retaining its receiver prevents any overlapping cost scan.
    let _worker = std::thread::Builder::new()
        .name("caut-budget-watch".to_string())
        .spawn(move || {
            let report = build_budget_report(&path, None, Utc::now());
            let _ = sender.send(report);
        })
        .map_err(|error| CautError::Config(format!("Cannot start budget evaluation: {error}")))?;
    receiver
        .await
        .map_err(|_| CautError::Config("Budget evaluation ended without a result".to_string()))?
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
        config: &QuotaAlertConfig,
        budget_path: PathBuf,
        origin: AlertOrigin,
        delivery: BudgetAlertDelivery,
    ) -> Self {
        Self {
            enabled: config.enabled,
            history_path: AppPaths::new().history_db_file(),
            budget_path,
            origin,
            monitor: None,
            delivery,
            failure: None,
        }
    }

    async fn observe(&mut self, report: &BudgetReport) {
        if !self.enabled || !report.configuration_present {
            return;
        }
        // SQLite writer contention must not block HTTP acceptance or Ctrl+C.
        // Keep one persistence worker at a time, without a runtime-owned thread
        // that would hold shutdown open after its receiver is dropped.
        let monitor = self.monitor.take();
        let history_path = self.history_path.clone();
        let budget_path = self.budget_path.clone();
        let origin = self.origin;
        let observation = report.clone();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("caut-budget-alerts".into())
            .spawn(move || {
                let result = (|| {
                    let monitor = match monitor {
                        Some(monitor) => monitor,
                        None => BudgetAlertMonitor::open(&history_path, &budget_path, origin)?,
                    };
                    let alerts = monitor.observe(&observation)?;
                    Ok((monitor, alerts))
                })();
                let _ = sender.send(result);
            });
        let result = match worker {
            Ok(_) => receiver.await.unwrap_or_else(|_| {
                Err(CautError::Config(
                    "Budget alert persistence ended without a result".into(),
                ))
            }),
            Err(error) => Err(CautError::Config(format!(
                "Cannot start budget alert persistence: {error}"
            ))),
        };
        match result {
            Ok((monitor, alerts)) => {
                self.monitor = Some(monitor);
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

/// Both long-running monitors use the same transition alerts and wait a full
/// interval after each scan. Dropping the future prevents any further scans.
pub(super) async fn monitor_budgets(
    path: Option<PathBuf>,
    origin: AlertOrigin,
    delivery: BudgetAlertDelivery,
    mut publish: impl AsyncFnMut(Result<BudgetReport>),
) {
    let Some(path) = path else {
        return std::future::pending().await;
    };
    let mut alerts = BudgetAlerts::default();
    let notification_config = crate::storage::config::Config::load_for_invocation().map_or_else(
        |error| {
            tracing::warn!("Cannot load budget notification settings: {error}");
            QuotaAlertConfig::default()
        },
        |config| config.notifications,
    );
    let mut notifications =
        BudgetNotifications::new(&notification_config, path.clone(), origin, delivery);
    loop {
        let result = check_budget(path.clone()).await;
        let messages = match &result {
            Ok(report) => {
                notifications.observe(report).await;
                alerts.record_report(report)
            }
            Err(error) => alerts.record_failure(&error.to_string()),
        };
        for message in messages {
            eprintln!("{message}");
        }
        publish(result).await;
        sleep(BUDGET_CHECK_INTERVAL).await;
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
    let mut ticker = interval(interval_duration);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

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

    let mut quota_alerts = if args.offline {
        QuotaAlerts::new(QuotaAlertConfig::default())
    } else {
        QuotaAlerts::persistent(config.notifications, AlertOrigin::Watch)
    };
    let budget_monitor = monitor_budgets(
        if args.offline {
            None
        } else {
            budget_config_path()
        },
        AlertOrigin::Watch,
        quota_alerts.budget_delivery(),
        async |_| {},
    );
    tokio::pin!(budget_monitor);

    let poller = UsagePoller::default();
    let usage_fetch = poller.poll(args);
    tokio::pin!(usage_fetch);
    let mut fetching_usage = false;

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
            mut results = &mut usage_fetch, if fetching_usage => {
                fetching_usage = false;
                results.apply_credit_visibility(args, format);
                state.update(Ok(results));
                render_watch_frame(&state, format, pretty, no_color)?;
                if let Some(payloads) = &state.last_results {
                    for alert in quota_alerts.observe(payloads, Utc::now()) {
                        eprintln!("{}", alert.message());
                    }
                }
            }
            () = &mut budget_monitor => unreachable!("budget monitoring continues until shutdown"),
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
            _ = ticker.tick(), if !fetching_usage => {
                usage_fetch.set(poller.poll(args));
                fetching_usage = true;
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
        assert!(collection_messages(&mut previous, failed.clone()).is_empty());
        let mut partial = failed.clone();
        partial.push("gemini receipt capture: some local usage could not be verified".into());
        let additional = collection_messages(&mut previous, partial);
        assert_eq!(additional.len(), 1);
        assert!(additional[0].contains("gemini"));
        assert!(collection_messages(&mut previous, failed).is_empty());
        assert_eq!(
            collection_messages(&mut previous, Vec::new()),
            ["[receipts] Local receipt capture warnings cleared"]
        );
        assert!(collection_messages(&mut previous, Vec::new()).is_empty());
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
        let mut notifications =
            BudgetNotifications::new(&config, config_path.clone(), AlertOrigin::Watch, delivery);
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
            let pending = notifications.observe(&observation);
            tokio::pin!(pending);
            tokio::select! {
                biased;
                () = &mut pending => panic!("storage should still be waiting for the writer"),
                () = sleep(Duration::from_millis(30)) => {}
            }
            assert!(started.elapsed() < Duration::from_secs(1));
            connection.execute_batch("ROLLBACK").unwrap();
            tokio::time::timeout(Duration::from_secs(5), pending)
                .await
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
    fn default_budget_file_is_opt_in_but_explicit_missing_paths_are_checked() {
        let temp = tempfile::tempdir().unwrap();
        let default = temp.path().join("budgets.toml");
        let explicit = temp.path().join("chosen.toml");
        assert!(configured_budget_path(None, default.clone()).is_none());
        assert_eq!(
            configured_budget_path(Some(explicit.clone()), default.clone()),
            Some(explicit)
        );
        std::fs::write(&default, "[global]\ndaily_cost_usd = 10\n").unwrap();
        assert_eq!(configured_budget_path(None, default.clone()), Some(default));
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
