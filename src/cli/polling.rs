//! Shared provider cooldowns for direct watch and dashboard refreshes.
//!
//! Saved-account selection stays identical to `usage`. Each provider has an
//! independent fetch batch, so one account's 429 cannot cancel another provider.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::args::UsageArgs;
use super::rotation::automatic::{self, AutomaticOutcome};
use super::usage::{
    PendingUsageReport, PollingScopes, UsageFetchReport, UsageResults, fetch_polled_usage,
    polling_selection_scopes,
};
use crate::core::circuit_breaker::{CircuitBreaker, FailureKind};
use crate::core::models::{ProviderPayload, UsageCacheInfo};
use crate::core::provider::Provider;
use crate::core::quota_alerts::{QuotaAlertPermit, QuotaAlertSink};
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;
use crate::storage::config::Config;

const SELECTION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const SELECTION_CHANGED: &str = "credentials, account selection, or provider policy changed during refresh; retrying the current selection";

/// One owner for independent provider schedules and a bounded latest-state
/// stream. Manual refresh cannot overlap a request or bypass its cooldown.
pub struct UsagePoller {
    updates: watch::Receiver<Option<UsageResults>>,
    refresh: mpsc::Sender<()>,
    task: JoinHandle<()>,
}

impl UsagePoller {
    pub(crate) fn start(
        args: UsageArgs,
        interval: Duration,
        alerts: Option<QuotaAlertSink>,
    ) -> Self {
        let selection_args = args.clone();
        Self::start_with(
            args,
            interval.max(Duration::from_secs(1)),
            move || {
                Ok((
                    automatic::monitor_config(&selection_args)?,
                    polling_selection_scopes(&selection_args)?,
                ))
            },
            |args, provider| async move { fetch_polled_usage(&args, &[provider]).await },
            alerts,
        )
    }

    fn start_with<S, F, Fut>(
        args: UsageArgs,
        interval: Duration,
        selection: S,
        fetch: F,
        alerts: Option<QuotaAlertSink>,
    ) -> Self
    where
        S: FnMut() -> Result<(Config, PollingScopes)> + Send + 'static,
        F: Fn(UsageArgs, Provider) -> Fut + Send + 'static,
        Fut: Future<Output = Result<PendingUsageReport>> + Send + 'static,
    {
        let (publish, updates) = watch::channel(None);
        let (refresh, requested) = mpsc::channel(1);
        let task = tokio::spawn(monitor(
            args, interval, selection, fetch, publish, requested, alerts,
        ));
        Self {
            updates,
            refresh,
            task,
        }
    }

    pub(crate) fn refresh(&self) {
        let _ = self.refresh.try_send(());
    }

    pub(crate) async fn changed(&mut self) -> Result<UsageResults> {
        self.updates.changed().await.map_err(|_| {
            CautError::Config("Usage monitoring ended before its next update".into())
        })?;
        self.updates
            .borrow_and_update()
            .clone()
            .ok_or_else(|| CautError::Config("Usage monitoring produced no observation".into()))
    }

    pub(crate) fn take_update(&mut self) -> Option<UsageResults> {
        self.updates.has_changed().ok().filter(|changed| *changed)?;
        self.updates.borrow_and_update().clone()
    }
}

impl Drop for UsagePoller {
    fn drop(&mut self) {
        // The task owns the provider futures directly, so aborting it also
        // cancels all in-flight requests and prevents later commits/rotation.
        self.task.abort();
    }
}

#[derive(Default)]
struct Coordinator {
    state: PollingState,
    config: Option<Config>,
    generations: HashMap<Provider, u64>,
    pending: HashMap<Provider, u64>,
    next: HashMap<Provider, Instant>,
}

impl Coordinator {
    fn reselect(&mut self, selected: Result<(Config, PollingScopes)>, offline: bool) -> bool {
        let now = Instant::now();
        let wall = Utc::now();
        let previous = self.state.selected.clone();
        let was_failed = self.state.selection_error.is_some();
        let (config, scopes) = match selected {
            Ok(selection) => selection,
            Err(error) => {
                let message = error.to_string();
                let changed = self.state.selection_error.as_deref() != Some(message.as_str());
                if !offline {
                    invalidate_prompt(&previous);
                }
                for provider in previous {
                    *self.generations.entry(provider).or_default() += 1;
                }
                self.config = None;
                self.state.selection_failed(&error);
                return changed;
            }
        };
        self.state
            .automatic_outcomes
            .retain(|provider, _| config.auto_switch.policy(*provider).is_some());
        let mut retired = self.state.select(scopes, now, wall);
        retired.extend(
            previous
                .iter()
                .copied()
                .filter(|provider| !self.state.selected.contains(provider)),
        );
        if !offline {
            invalidate_prompt(&retired);
        }
        for &provider in &retired {
            *self.generations.entry(provider).or_default() += 1;
            self.next.insert(provider, now);
            self.state.failed(provider, SELECTION_CHANGED, wall);
        }
        for &provider in &self.state.selected {
            if !previous.contains(&provider) {
                *self.generations.entry(provider).or_default() += 1;
                self.next.insert(provider, now);
            }
        }
        let changed = was_failed || previous != self.state.selected || !retired.is_empty();
        self.config = Some(config);
        changed
    }

    fn request_refresh(&mut self) {
        for &provider in &self.state.selected {
            if !self.pending.contains_key(&provider) {
                self.next.insert(provider, Instant::now());
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.state
            .selected
            .iter()
            .filter(|provider| !self.pending.contains_key(*provider))
            .filter_map(|provider| self.next.get(provider).copied())
            .min()
    }

    fn admit(&mut self, offline: bool, interval: Duration) -> (Vec<(Provider, u64)>, bool) {
        let now = Instant::now();
        let wall = Utc::now();
        let mut admitted = Vec::new();
        let mut cooling_down = false;
        for provider in self.state.selected.clone() {
            if self.pending.contains_key(&provider)
                || self
                    .next
                    .get(&provider)
                    .is_some_and(|deadline| *deadline > now)
            {
                continue;
            }
            if self.state.admit_provider(provider, offline, now, wall) {
                let generation = self.generations[&provider];
                self.pending.insert(provider, generation);
                admitted.push((provider, generation));
            } else {
                cooling_down = true;
                self.next.insert(provider, now + interval);
            }
        }
        (admitted, cooling_down)
    }

    fn complete(
        &mut self,
        args: &UsageArgs,
        interval: Duration,
        provider: Provider,
        generation: u64,
        pending: Result<PendingUsageReport>,
    ) -> Vec<ProviderPayload> {
        self.pending.remove(&provider);
        let now = Instant::now();
        let wall = Utc::now();
        let current = pending
            .as_ref()
            .is_ok_and(|report| self.accepts(provider, generation, &report.polling_scopes()));
        // Retired requests still own their admission slot until completion.
        // Preserve any received Retry-After even if their data is obsolete.
        if !current
            && let Ok(report) = &pending
            && let Some(error) = report.rate_limit_error()
        {
            self.state
                .circuits
                .entry(provider)
                .or_default()
                .record_failure(error, now, wall);
        }
        let mut observed = Vec::new();
        match pending {
            Ok(report) if current => {
                let committed = report.commit();
                observed.clone_from(&committed.results.payloads);
                if let Some(config) = &self.config {
                    self.state
                        .observe_automatic(args, config, provider, &committed);
                }
                self.state.apply(provider, committed, now, wall);
            }
            Ok(_) => self.state.failed(provider, SELECTION_CHANGED, wall),
            Err(error) => self.state.failed(provider, &error.to_string(), wall),
        }
        self.next.insert(
            provider,
            if self.generations.get(&provider) == Some(&generation) {
                now + interval
            } else {
                now
            },
        );
        observed
    }

    fn publish(&self, updates: &watch::Sender<Option<UsageResults>>) {
        updates.send_replace(Some(self.state.snapshot(Instant::now(), Utc::now())));
    }

    fn accepts(&self, provider: Provider, generation: u64, captured: &PollingScopes) -> bool {
        self.config.is_some()
            && self.state.selected.contains(&provider)
            && self.generations.get(&provider) == Some(&generation)
            && captured.contains_key(&provider)
            && captured.get(&provider) == self.state.credentials.get(&provider)
    }
}

async fn monitor<S, F, Fut>(
    args: UsageArgs,
    interval: Duration,
    mut selection: S,
    fetch: F,
    updates: watch::Sender<Option<UsageResults>>,
    mut refresh: mpsc::Receiver<()>,
    mut alerts: Option<QuotaAlertSink>,
) where
    S: FnMut() -> Result<(Config, PollingScopes)>,
    F: Fn(UsageArgs, Provider) -> Fut,
    Fut: Future<Output = Result<PendingUsageReport>>,
{
    let mut state = Coordinator::default();
    state.reselect(selection(), args.offline);
    if state.state.selection_error.is_some() {
        state.publish(&updates);
    }
    let mut requests = FuturesUnordered::new();
    let mut ready: VecDeque<(Provider, u64, Result<PendingUsageReport>)> = VecDeque::new();
    let mut alert_admission: Option<QuotaAlertPermit> = None;
    let mut selections = tokio::time::interval(interval.min(SELECTION_CHECK_INTERVAL));
    selections.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // Continue polling network responses even while alert history is busy.
        // Completed requests retain their provider slot, bounding this queue to
        // one per provider and preserving received 429s across selection changes.
        let completable = if alerts.is_none() || alert_admission.is_some() {
            (!ready.is_empty()).then_some(0)
        } else {
            ready.iter().position(|(provider, generation, report)| {
                !report.as_ref().is_ok_and(|report| {
                    state.accepts(*provider, *generation, &report.polling_scopes())
                })
            })
        };
        if let Some(index) = completable {
            let (provider, generation, report) = ready.remove(index).expect("ready completion");
            state.reselect(selection(), args.offline);
            let observed = state.complete(&args, interval, provider, generation, report);
            if !observed.is_empty()
                && let Some(admission) = alert_admission.take()
            {
                // This FIFO receives every accepted observation before the UI's
                // latest-state stream can coalesce high/low/high transitions.
                admission.submit(observed, Utc::now());
            }
            state.publish(&updates);
            continue;
        }
        let (admitted, cooling_down) = state.admit(args.offline, interval);
        if cooling_down {
            state.publish(&updates);
        }
        for (provider, generation) in admitted {
            let request = fetch(args.clone(), provider);
            requests.push(async move { (provider, generation, request.await) });
        }
        let deadline = state.deadline();
        tokio::select! {
            // Observe ready cooldown responses before a timer/manual refresh.
            biased;
            Some((provider, generation, report)) = requests.next(), if !requests.is_empty() => {
                ready.push_back((provider, generation, report));
            }
            () = updates.closed() => return,
            () = async {
                match &alerts {
                    Some(alerts) => alerts.closed().await,
                    None => std::future::pending().await,
                }
            } => {
                // The view owns the visible failure message. Release both the
                // dead sender and any reserved slot even if requests never finish.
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
            requested = refresh.recv() => {
                if requested.is_none() { return; }
                if state.reselect(selection(), args.offline) { state.publish(&updates); }
                state.request_refresh();
                if state.state.selection_error.is_some() { state.publish(&updates); }
            }
            _ = selections.tick() => {
                if state.reselect(selection(), args.offline) { state.publish(&updates); }
            }
            () = async {
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                } else { std::future::pending().await }
            } => {
                if state.reselect(selection(), args.offline) { state.publish(&updates); }
            }
        }
    }
}

fn invalidate_prompt(providers: &[Provider]) {
    if !providers.is_empty()
        && let Err(error) = super::prompt::invalidate_provider_cache(providers)
    {
        tracing::warn!("Cannot invalidate previous account prompt data: {error}");
    }
}

#[derive(Default)]
struct PollingState {
    selected: Vec<Provider>,
    // Fingerprints stay private. Keep previous selections and cooldowns when a
    // provider is temporarily disabled, so re-enabling cannot bypass a 429.
    credentials: PollingScopes,
    circuits: HashMap<Provider, CircuitBreaker>,
    payloads: Vec<ProviderPayload>,
    errors: HashMap<Provider, Vec<String>>,
    automatic_outcomes: HashMap<Provider, AutomaticOutcome>,
    selection_error: Option<String>,
}

impl PollingState {
    fn observe_automatic(
        &mut self,
        args: &UsageArgs,
        config: &crate::storage::config::Config,
        provider: Provider,
        report: &UsageFetchReport,
    ) {
        if let Some(outcome) = automatic::observe(args, config, provider, report, "watch") {
            if self.automatic_outcomes.get(&provider) != Some(&outcome)
                && outcome.status != "healthy"
            {
                outcome.log();
            }
            self.automatic_outcomes.insert(provider, outcome);
        } else {
            self.automatic_outcomes.remove(&provider);
        }
    }

    fn select(
        &mut self,
        scopes: PollingScopes,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) -> Vec<Provider> {
        self.selection_error = None;
        self.selected = Provider::ALL
            .iter()
            .copied()
            .filter(|provider| scopes.contains_key(provider))
            .collect();
        let mut changed = Vec::new();
        for (provider, scope) in scopes {
            if self
                .credentials
                .get(&provider)
                .is_some_and(|old| *old != scope)
            {
                changed.push(provider);
                self.errors.remove(&provider);
                if let Some(circuit) = self.circuits.get_mut(&provider)
                    && circuit
                        .health(provider.cli_name(), now, wall_now)
                        .last_failure_kind
                        == Some(FailureKind::Authentication)
                {
                    circuit.credentials_changed(now);
                }
            }
            self.credentials.insert(provider, scope);
        }
        self.payloads.retain(|payload| {
            Provider::from_cli_name(&payload.provider).is_ok_and(|provider| {
                self.selected.contains(&provider) && !changed.contains(&provider)
            })
        });
        self.errors
            .retain(|provider, _| self.selected.contains(provider));
        self.automatic_outcomes
            .retain(|provider, _| self.selected.contains(provider) && !changed.contains(provider));
        changed
    }

    fn selection_failed(&mut self, error: &CautError) {
        self.payloads.clear();
        self.errors.clear();
        self.automatic_outcomes.clear();
        self.selected.clear();
        self.selection_error = Some(error.to_string());
        for circuit in self.circuits.values_mut() {
            circuit.cancel_probe();
        }
    }

    fn admit_provider(
        &mut self,
        provider: Provider,
        offline: bool,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) -> bool {
        if offline || self.circuits.entry(provider).or_default().try_acquire(now) {
            return true;
        }
        for payload in &mut self.payloads {
            if payload.provider == provider.cli_name() {
                mark_cached(payload, "Provider refresh is in cooldown", wall_now);
            }
        }
        false
    }

    #[cfg(test)]
    fn admit(&mut self, offline: bool, now: Instant, wall_now: DateTime<Utc>) -> Vec<Provider> {
        self.selected
            .clone()
            .into_iter()
            .filter(|&provider| self.admit_provider(provider, offline, now, wall_now))
            .collect()
    }

    fn failed(&mut self, provider: Provider, message: &str, now: DateTime<Utc>) {
        if let Some(circuit) = self.circuits.get_mut(&provider) {
            circuit.cancel_probe();
        }
        if !self.selected.contains(&provider) {
            return;
        }
        for payload in &mut self.payloads {
            if payload.provider == provider.cli_name() {
                mark_cached(payload, message, now);
            }
        }
        self.errors.insert(
            provider,
            vec![format!("{}: {message}", provider.cli_name())],
        );
    }

    fn apply(
        &mut self,
        provider: Provider,
        report: UsageFetchReport,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) {
        let circuit = self.circuits.entry(provider).or_default();
        let succeeded = report
            .outcomes
            .iter()
            .any(|outcome| outcome.error.is_none());
        let failure = report
            .outcomes
            .iter()
            .filter_map(|outcome| outcome.error.as_ref())
            .max_by_key(|error| (rate_limited(error), error.retry_after()));
        if let Some(error) = failure.filter(|error| !succeeded || rate_limited(error)) {
            circuit.record_failure(error, now, wall_now);
        } else if succeeded {
            circuit.record_success(wall_now);
        } else {
            circuit.cancel_probe();
        }
        let UsageResults { payloads, errors } = report.results;
        let selected_scopes = self.credentials.get(&provider);
        // Failed accounts retain their own previous observation. Fresh sibling
        // accounts keep live provenance; a provider-wide error cannot turn one
        // account's quota into another account's measurement.
        self.payloads.retain_mut(|old| {
            if old.provider != provider.cli_name() {
                return true;
            }
            if payloads.iter().any(|new| same_account(old, new)) {
                return false;
            }
            if !old.observation_scope.as_ref().is_some_and(|scope| {
                selected_scopes.is_some_and(|selected| {
                    selected
                        .cache_scopes
                        .iter()
                        .any(|value| value.as_ref() == Some(scope))
                })
            }) {
                return false;
            }
            if let Some(error) = errors.first() {
                mark_cached(old, error, wall_now);
            }
            true
        });
        self.payloads.extend(payloads);
        self.errors.insert(provider, errors);
    }

    fn snapshot(&self, now: Instant, wall_now: DateTime<Utc>) -> UsageResults {
        let mut errors: Vec<_> = self.selection_error.iter().cloned().collect();
        for provider in &self.selected {
            errors.extend(self.errors.get(provider).into_iter().flatten().cloned());
            if let Some(outcome) = self.automatic_outcomes.get(provider)
                && outcome.status == "blocked"
            {
                errors.push(format!(
                    "{}: automatic selection blocked: {}",
                    outcome.provider, outcome.message
                ));
            }
            if let Some(circuit) = self.circuits.get(provider)
                && let Some(seconds) = circuit
                    .health(provider.cli_name(), now, wall_now)
                    .retry_after_seconds
                && seconds > 0
            {
                errors.push(format!(
                    "{}: provider cooldown; retrying in {seconds}s",
                    provider.cli_name()
                ));
            }
        }
        let payloads = self
            .payloads
            .iter()
            .cloned()
            .map(|mut payload| {
                age_observation(&mut payload, wall_now);
                payload
            })
            .collect();
        UsageResults { payloads, errors }
    }
}

pub(super) fn same_account(left: &ProviderPayload, right: &ProviderPayload) -> bool {
    left.provider == right.provider
        && match (&left.observation_scope, &right.observation_scope) {
            (Some(left), Some(right)) => left == right,
            (None, None) => {
                left.account == right.account && left.usage.identity == right.usage.identity
            }
            _ => false,
        }
}

const fn rate_limited(error: &CautError) -> bool {
    matches!(
        error,
        CautError::RateLimited { .. }
            | CautError::ProviderApiError {
                status_code: Some(429),
                ..
            }
    )
}

pub(super) fn mark_cached(payload: &mut ProviderPayload, message: &str, now: DateTime<Utc>) {
    let observed = payload
        .cache
        .as_ref()
        .map_or(payload.usage.updated_at, |cache| cache.cached_at);
    let previously_stale = payload.cache.as_ref().is_some_and(|cache| cache.stale);
    payload.cache = Some(UsageCacheInfo {
        cached_at: observed,
        age_seconds: 0,
        stale: previously_stale,
        reason: "fallback".into(),
        fetch_error: Some(message.into()),
    });
    age_observation(payload, now);
}

pub(super) fn age_observation(payload: &mut ProviderPayload, now: DateTime<Utc>) {
    let observed = payload
        .cache
        .as_ref()
        .map_or(payload.usage.updated_at, |cache| cache.cached_at);
    let age = u64::try_from((now - observed).num_seconds().max(0)).unwrap_or(u64::MAX);
    let outdated = observed > now || age > DEFAULT_OFFLINE_TTL_SECS;
    if let Some(cache) = &mut payload.cache {
        cache.age_seconds = age;
        cache.stale |= outdated;
    } else if outdated {
        payload.cache = Some(UsageCacheInfo {
            cached_at: observed,
            age_seconds: age,
            stale: true,
            reason: "offline".into(),
            fetch_error: None,
        });
    }
    if payload.cache.is_some() {
        payload.forecasts = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::usage::{ProviderFetchResult, ProviderPollingScope};
    use crate::test_utils::make_test_provider_payload;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    struct ActiveRequest(Arc<AtomicUsize>);

    impl ActiveRequest {
        fn start(active: Arc<AtomicUsize>) -> Self {
            assert_eq!(
                active.fetch_add(1, Ordering::SeqCst),
                0,
                "overlapping provider requests"
            );
            Self(active)
        }
    }

    impl Drop for ActiveRequest {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn fixture_selection() -> (Config, PollingScopes) {
        (
            Config::default(),
            HashMap::from([
                (Provider::Codex, selected_scope(&[Some("slow")])),
                (Provider::Claude, selected_scope(&[Some("fast")])),
            ]),
        )
    }

    #[tokio::test]
    async fn completed_provider_publishes_and_repeats_while_peer_remains_pending() {
        let slow_calls = Arc::new(AtomicUsize::new(0));
        let fast_calls = Arc::new(AtomicUsize::new(0));
        let slow_active = Arc::new(AtomicUsize::new(0));
        let fast_active = Arc::new(AtomicUsize::new(0));
        let slow = Arc::clone(&slow_calls);
        let fast = Arc::clone(&fast_calls);
        let pending_slow = Arc::clone(&slow_active);
        let pending_fast = Arc::clone(&fast_active);
        let mut monitor = UsagePoller::start_with(
            UsageArgs::default(),
            Duration::from_millis(30),
            || Ok(fixture_selection()),
            move |_, provider| {
                let slow = Arc::clone(&slow);
                let fast = Arc::clone(&fast);
                let pending_slow = Arc::clone(&pending_slow);
                let pending_fast = Arc::clone(&pending_fast);
                async move {
                    if provider == Provider::Codex {
                        let _active = ActiveRequest::start(pending_slow);
                        slow.fetch_add(1, Ordering::SeqCst);
                        return std::future::pending().await;
                    }
                    let _active = ActiveRequest::start(pending_fast);
                    let sequence = fast.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    // A completed preparation error is still a publishable
                    // provider result; no provider credentials are needed here.
                    Err(CautError::Config(format!("fast result {sequence}")))
                }
            },
            None,
        );
        for sequence in 1..=2 {
            let result = tokio::time::timeout(Duration::from_secs(2), monitor.changed())
                .await
                .unwrap()
                .unwrap();
            assert!(
                result
                    .errors
                    .iter()
                    .any(|error| error.contains(&format!("fast result {sequence}"))),
                "{:?}",
                result.errors
            );
            assert_eq!(slow_calls.load(Ordering::SeqCst), 1);
            assert_eq!(slow_active.load(Ordering::SeqCst), 1);
        }
        // Multiple keypresses coalesce and never overlap an active provider.
        for _ in 0..100 {
            monitor.refresh();
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), monitor.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(fast_calls.load(Ordering::SeqCst) >= 3);
        assert_eq!(slow_calls.load(Ordering::SeqCst), 1);
        drop(monitor);
        tokio::time::timeout(Duration::from_secs(2), async {
            while slow_active.load(Ordering::SeqCst) != 0 || fast_active.load(Ordering::SeqCst) != 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dropping the monitor must cancel owned requests");
    }

    #[tokio::test]
    async fn dropping_an_unpolled_usage_monitor_starts_no_requests() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let monitor = UsagePoller::start_with(
            UsageArgs::default(),
            Duration::from_millis(20),
            || Ok(fixture_selection()),
            move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                async { Err(CautError::Config("unexpected request".into())) }
            },
            None,
        );
        drop(monitor);
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn full_alert_queue_preserves_selection_controls_and_bounded_shutdown() {
        use crate::core::quota_alerts::{QuotaAlertConfig, QuotaAlertMonitor, QuotaAlerts};

        let detector =
            QuotaAlertMonitor::start(QuotaAlerts::new(QuotaAlertConfig::default())).unwrap();
        let sink = detector.sink();
        let mut occupied = Vec::new();
        for _ in 0..64 {
            let Ok(admission) =
                tokio::time::timeout(Duration::from_millis(20), sink.reserve()).await
            else {
                break;
            };
            occupied.push(admission.unwrap());
        }
        assert!(!occupied.is_empty() && occupied.len() < 64);

        let retired = Arc::new(AtomicBool::new(false));
        let selected = Arc::clone(&retired);
        let active = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&active);
        let mut poller = UsagePoller::start_with(
            UsageArgs {
                offline: true,
                ..UsageArgs::default()
            },
            Duration::from_secs(30),
            move || {
                let scopes = if selected.load(Ordering::SeqCst) {
                    HashMap::new()
                } else {
                    HashMap::from([(Provider::Codex, selected_scope(&[Some("work")]))])
                };
                Ok((Config::default(), scopes))
            },
            move |_, _| {
                let requests = Arc::clone(&requests);
                async move {
                    let _active = ActiveRequest::start(requests);
                    std::future::pending().await
                }
            },
            Some(sink),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        retired.store(true, Ordering::SeqCst);
        poller.refresh();
        let update = tokio::time::timeout(Duration::from_secs(2), poller.changed())
            .await
            .expect("a full alert FIFO must not block credential or refresh controls")
            .unwrap();
        assert!(update.payloads.is_empty());
        assert_eq!(active.load(Ordering::SeqCst), 1);
        drop(poller);
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queued alert admission must not hold monitor shutdown");
    }

    #[tokio::test]
    async fn alert_worker_disconnect_releases_idle_admission_without_stopping_usage() {
        use crate::core::quota_alerts::{QuotaAlertConfig, QuotaAlertMonitor, QuotaAlerts};

        let detector =
            QuotaAlertMonitor::start(QuotaAlerts::new(QuotaAlertConfig::default())).unwrap();
        let sink = detector.sink();
        let active = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&active);
        let poller = UsagePoller::start_with(
            UsageArgs {
                offline: true,
                ..UsageArgs::default()
            },
            Duration::from_secs(30),
            || {
                Ok((
                    Config::default(),
                    HashMap::from([(Provider::Codex, selected_scope(&[Some("work")]))]),
                ))
            },
            move |_, _| {
                let requests = Arc::clone(&requests);
                async move {
                    let _active = ActiveRequest::start(requests);
                    std::future::pending().await
                }
            },
            Some(sink.clone()),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            // The view, this test, the coordinator and its reserved permit each
            // hold one sender. No response will arrive to consume that permit.
            while sink.input_owners() != 4 || active.load(Ordering::SeqCst) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(detector);
        tokio::time::timeout(Duration::from_secs(2), async {
            while sink.input_owners() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker disconnection must release an idle permit and producer");
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert!(
            !poller.task.is_finished(),
            "usage monitoring remains available"
        );
        drop(poller);
    }

    #[test]
    fn selection_generations_retire_pending_results_even_after_returning_to_old_credentials() {
        let mut state = Coordinator::default();
        state.reselect(Ok(fixture_selection()), true);
        let (started, _) = state.admit(true, Duration::from_secs(30));
        let generation = started
            .iter()
            .find(|(provider, _)| *provider == Provider::Codex)
            .unwrap()
            .1;
        let captured = fixture_selection().1;
        assert!(state.accepts(Provider::Codex, generation, &captured));
        let mut replacement = captured.clone();
        replacement.insert(Provider::Codex, selected_scope(&[Some("replacement")]));
        state.reselect(Ok((Config::default(), replacement)), true);
        assert!(!state.accepts(Provider::Codex, generation, &captured));
        state.reselect(Ok(fixture_selection()), true);
        assert!(!state.accepts(Provider::Codex, generation, &captured));
        state.request_refresh();
        assert!(
            state.admit(true, Duration::from_secs(30)).0.is_empty(),
            "a retired request still owns its provider's admission slot"
        );
        state.reselect(Err(CautError::Config("broken selection".into())), true);
        state.reselect(Ok(fixture_selection()), true);
        assert!(!state.accepts(Provider::Codex, generation, &captured));
    }

    #[test]
    fn manual_refresh_preserves_active_probe_and_server_cooldown() {
        let mut state = Coordinator::default();
        state.reselect(Ok(fixture_selection()), true);
        let now = Instant::now();
        let wall = Utc::now();
        state
            .state
            .circuits
            .entry(Provider::Codex)
            .or_default()
            .record_failure(&limited(Provider::Codex, 3600), now, wall);
        state
            .state
            .circuits
            .entry(Provider::Claude)
            .or_default()
            .record_failure(
                &limited(Provider::Claude, 1),
                now.checked_sub(Duration::from_secs(61)).unwrap(),
                wall - chrono::Duration::seconds(61),
            );
        for _ in 0..3 {
            state.reselect(Ok(fixture_selection()), true);
            state.request_refresh();
            let (admitted, cooling) = state.admit(false, Duration::from_secs(30));
            assert!(cooling);
            assert!(
                admitted
                    .iter()
                    .all(|(provider, _)| *provider == Provider::Claude)
            );
            assert_eq!(
                state.state.circuits[&Provider::Claude]
                    .health("claude", now, wall)
                    .state,
                crate::storage::CircuitState::HalfOpen
            );
        }
        assert_eq!(state.pending.len(), 1);
        assert!(state.pending.contains_key(&Provider::Claude));
        assert!(!state.pending.contains_key(&Provider::Codex));
        assert!(
            state
                .state
                .snapshot(now, wall)
                .errors
                .iter()
                .any(|error| error.contains("cooldown"))
        );
    }

    fn selected_scope(scopes: &[Option<&str>]) -> ProviderPollingScope {
        ProviderPollingScope {
            selection: scopes
                .iter()
                .map(|scope| format!("selected:{scope:?}"))
                .collect(),
            cache_scopes: scopes
                .iter()
                .map(|scope| scope.map(str::to_string))
                .collect(),
        }
    }

    fn sample(
        provider: Provider,
        label: &str,
        scope: Option<&str>,
        at: DateTime<Utc>,
    ) -> ProviderPayload {
        let mut payload = make_test_provider_payload(provider.cli_name(), "oauth");
        payload.account = Some(label.into());
        payload.observation_scope = scope.map(str::to_string);
        payload.usage.updated_at = at;
        payload
    }

    fn report(
        provider: Provider,
        payloads: Vec<ProviderPayload>,
        error: Option<CautError>,
    ) -> UsageFetchReport {
        let errors = error
            .as_ref()
            .map(ToString::to_string)
            .into_iter()
            .collect();
        UsageFetchReport {
            results: UsageResults { payloads, errors },
            outcomes: vec![ProviderFetchResult {
                provider,
                snapshot_id: error.is_none().then_some(1),
                error,
            }],
        }
    }

    fn limited(provider: Provider, seconds: u64) -> CautError {
        CautError::RateLimited {
            provider: provider.cli_name().into(),
            retry_after: Some(Duration::from_secs(seconds)),
            message: "slow down".into(),
        }
    }

    #[test]
    fn history_degradation_keeps_live_polling_and_clears_after_recovery() {
        let now = Instant::now();
        let wall = Utc::now();
        let mut state = PollingState::default();
        state.select(
            HashMap::from([(Provider::Codex, selected_scope(&[Some("work")]))]),
            now,
            wall,
        );
        let storage_error = "codex [work]: history observation was not saved: database is locked";
        for _ in 0..4 {
            let mut failed = report(
                Provider::Codex,
                vec![sample(Provider::Codex, "work", Some("work"), wall)],
                None,
            );
            failed.outcomes[0].snapshot_id = None;
            failed.results.errors.push(storage_error.into());
            state.apply(Provider::Codex, failed, now, wall);
            let snapshot = state.snapshot(now, wall);
            assert_eq!(snapshot.errors, vec![storage_error.to_string()]);
            assert_eq!(snapshot.payloads.len(), 1);
            assert!(snapshot.payloads[0].cache.is_none());
            assert_eq!(state.admit(false, now, wall), vec![Provider::Codex]);
        }
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![sample(Provider::Codex, "work", Some("work"), wall)],
                None,
            ),
            now,
            wall,
        );
        assert_eq!(state.snapshot(now, wall).errors, Vec::<String>::new());
        assert!(state.snapshot(now, wall).payloads[0].cache.is_none());
    }

    fn assert_peer_progress_and_fallback_age(
        state: &PollingState,
        now: Instant,
        wall: DateTime<Utc>,
        later: DateTime<Utc>,
    ) {
        let result = state.snapshot(now + Duration::from_secs(1000), later);
        let cached = result
            .payloads
            .iter()
            .find(|payload| payload.provider == "codex")
            .unwrap();
        assert_eq!(cached.usage.updated_at, wall);
        assert_eq!(cached.cache.as_ref().unwrap().age_seconds, 1000);
        assert!(
            !cached.cache.as_ref().unwrap().stale,
            "a recent fallback keeps its real age"
        );
        let expired = state.snapshot(
            now,
            wall + chrono::Duration::seconds(i64::try_from(DEFAULT_OFFLINE_TTL_SECS + 1).unwrap()),
        );
        assert!(
            expired
                .payloads
                .iter()
                .find(|payload| payload.provider == "codex")
                .unwrap()
                .cache
                .as_ref()
                .unwrap()
                .stale
        );
        assert!(
            result
                .payloads
                .iter()
                .find(|payload| payload.provider == "claude")
                .unwrap()
                .cache
                .is_none()
        );
        assert!(result.errors.iter().any(|error| error.contains("2600s")));
    }

    #[test]
    fn throttled_provider_stops_fetching_while_peers_continue_and_one_probe_recovers() {
        let now = Instant::now();
        let wall = Utc::now();
        let mut state = PollingState::default();
        state.select(
            HashMap::from([
                (Provider::Codex, selected_scope(&[Some("codex-scope")])),
                (Provider::Claude, selected_scope(&[Some("claude-scope")])),
            ]),
            now,
            wall,
        );
        assert_eq!(state.admit(false, now, wall).len(), 2);
        for (provider, scope) in [
            (Provider::Codex, "codex-scope"),
            (Provider::Claude, "claude-scope"),
        ] {
            state.apply(
                provider,
                report(
                    provider,
                    vec![sample(provider, "work", Some(scope), wall)],
                    None,
                ),
                now,
                wall,
            );
        }
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![],
                Some(limited(Provider::Codex, 3600)),
            ),
            now,
            wall,
        );
        assert_eq!(
            state.admit(false, now + Duration::from_secs(1000), wall),
            vec![Provider::Claude]
        );
        let later = wall + chrono::Duration::seconds(1000);
        state.apply(
            Provider::Claude,
            report(
                Provider::Claude,
                vec![sample(
                    Provider::Claude,
                    "work",
                    Some("claude-scope"),
                    later,
                )],
                None,
            ),
            now,
            later,
        );
        assert_peer_progress_and_fallback_age(&state, now, wall, later);
        let recovered = now + Duration::from_secs(3600);
        assert!(
            state
                .admit(false, recovered, wall)
                .contains(&Provider::Codex)
        );
        assert!(
            !state
                .admit(false, recovered, wall)
                .contains(&Provider::Codex)
        );
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![sample(Provider::Codex, "work", Some("codex-scope"), later)],
                None,
            ),
            recovered,
            later,
        );
        assert!(
            state
                .admit(false, recovered, later)
                .contains(&Provider::Codex)
        );
        assert!(
            state
                .snapshot(recovered, later)
                .payloads
                .iter()
                .find(|payload| payload.provider == "codex")
                .unwrap()
                .cache
                .is_none()
        );
    }

    #[test]
    fn credential_changes_recover_auth_failures_but_never_bypass_provider_cooldowns() {
        let now = Instant::now();
        let wall = Utc::now();
        let mut state = PollingState::default();
        let scopes =
            |scope: &str| HashMap::from([(Provider::Codex, selected_scope(&[Some(scope)]))]);
        state.select(scopes("old"), now, wall);
        state.admit(false, now, wall);
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![],
                Some(CautError::AuthExpired {
                    provider: "codex".into(),
                }),
            ),
            now,
            wall,
        );
        state.select(scopes("old"), now, wall);
        assert_eq!(state.admit(false, now, wall), [] as [Provider; 0]);
        state.select(scopes("new"), now, wall);
        assert_eq!(state.admit(false, now, wall), vec![Provider::Codex]);
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![sample(Provider::Codex, "work", Some("new"), wall)],
                Some(limited(Provider::Codex, 7200)),
            ),
            now,
            wall,
        );
        state.select(scopes("replacement"), now, wall);
        assert_eq!(state.admit(false, now, wall), [] as [Provider; 0]);
        assert!(state.snapshot(now, wall).payloads.is_empty());
        state.select(HashMap::new(), now, wall);
        state.select(scopes("replacement"), now, wall);
        assert_eq!(state.admit(false, now, wall), [] as [Provider; 0]);
        assert!(
            state
                .snapshot(now, wall)
                .errors
                .iter()
                .any(|error| error.contains("7200s"))
        );
    }

    #[test]
    fn account_retention_requires_a_verified_scope_and_never_merges_native_logins() {
        let now = Instant::now();
        let wall = Utc::now();
        let mut state = PollingState::default();
        state.select(
            HashMap::from([(Provider::Codex, selected_scope(&[Some("a"), Some("b")]))]),
            now,
            wall,
        );
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![
                    sample(Provider::Codex, "same label", Some("a"), wall),
                    sample(Provider::Codex, "same label", Some("b"), wall),
                ],
                None,
            ),
            now,
            wall,
        );
        let mut partial = report(
            Provider::Codex,
            vec![sample(Provider::Codex, "same label", Some("a"), wall)],
            Some(CautError::TimeoutWithProvider {
                provider: "codex".into(),
                seconds: 30,
            }),
        );
        partial.outcomes.push(ProviderFetchResult {
            provider: Provider::Codex,
            snapshot_id: Some(2),
            error: None,
        });
        state.apply(Provider::Codex, partial, now, wall);
        let rows = state.snapshot(now, wall).payloads;
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .find(|row| row.observation_scope.as_deref() == Some("a"))
                .unwrap()
                .cache
                .is_none()
        );
        assert!(
            rows.iter()
                .find(|row| row.observation_scope.as_deref() == Some("b"))
                .unwrap()
                .cache
                .is_some()
        );
        state.select(
            HashMap::from([(Provider::Codex, selected_scope(&[None]))]),
            now,
            wall,
        );
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![sample(Provider::Codex, "old native login", None, wall)],
                None,
            ),
            now,
            wall,
        );
        state.apply(
            Provider::Codex,
            report(
                Provider::Codex,
                vec![sample(Provider::Codex, "new native login", None, wall)],
                None,
            ),
            now,
            wall,
        );
        let rows = state.snapshot(now, wall).payloads;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account.as_deref(), Some("new native login"));
        state.selection_failed(&CautError::Config("selected account was removed".into()));
        assert!(state.snapshot(now, wall).payloads.is_empty());
    }
}
