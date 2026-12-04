//! Shared provider cooldowns for direct watch and dashboard refreshes.
//!
//! Saved-account selection stays identical to `usage`. Each provider has an
//! independent fetch batch, so one account's 429 cannot cancel another provider.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Mutex;

use super::args::UsageArgs;
use super::rotation::automatic::{self, AutomaticOutcome};
use super::usage::{
    PollingScopes, UsageFetchReport, UsageResults, fetch_polled_usage, polling_selection_scopes,
};
use crate::core::circuit_breaker::{CircuitBreaker, FailureKind};
use crate::core::models::{ProviderPayload, UsageCacheInfo};
use crate::core::provider::Provider;
use crate::error::CautError;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

/// Clones share admission state; a manual dashboard refresh cannot bypass a
/// cooldown or overlap another request using the same coordinator.
#[derive(Clone, Default)]
pub struct UsagePoller {
    inner: Arc<Mutex<PollingState>>,
}

impl UsagePoller {
    pub(crate) async fn poll(&self, args: &UsageArgs) -> UsageResults {
        let mut state = self.inner.lock().await;
        // A cancelled previous poll may have reserved a recovery probe. The
        // mutex proves no previous poll remains active when this one begins.
        for circuit in state.circuits.values_mut() {
            circuit.cancel_probe();
        }
        let config = match automatic::monitor_config(args) {
            Ok(config) => config,
            Err(error) => {
                invalidate_prompt(&state.selected);
                state.selection_failed(&error);
                return state.snapshot(Instant::now(), Utc::now());
            }
        };
        state
            .automatic_outcomes
            .retain(|provider, _| config.auto_switch.policy(*provider).is_some());
        let scopes = match polling_selection_scopes(args) {
            Ok(scopes) => scopes,
            Err(error) => {
                invalidate_prompt(&state.selected);
                state.selection_failed(&error);
                return state.snapshot(Instant::now(), Utc::now());
            }
        };
        let changed = state.select(scopes, Instant::now(), Utc::now());
        invalidate_prompt(&changed);
        let permitted = state.admit(args.offline, Instant::now(), Utc::now());
        let mut requests: FuturesUnordered<_> = permitted
            .into_iter()
            .map(|provider| async move { (provider, fetch_polled_usage(args, &[provider]).await) })
            .collect();
        while let Some((provider, pending)) = requests.next().await {
            let now = Instant::now();
            let wall_now = Utc::now();
            let selected = polling_selection_scopes(args);
            let current = match (&pending, &selected) {
                (Ok(report), Ok(scopes)) => {
                    let captured = report.polling_scopes();
                    captured.contains_key(&provider)
                        && captured.get(&provider) == scopes.get(&provider)
                }
                _ => false,
            };
            // A received cooldown survives a credential switch or broken
            // registry, even when its observation must never be committed.
            if !current
                && let Ok(report) = &pending
                && let Some(error) = report.rate_limit_error()
            {
                state
                    .circuits
                    .entry(provider)
                    .or_default()
                    .record_failure(error, now, wall_now);
            }
            match selected {
                Ok(scopes) => {
                    let changed = state.select(scopes, now, wall_now);
                    invalidate_prompt(&changed);
                }
                Err(error) => {
                    invalidate_prompt(&state.selected);
                    state.selection_failed(&error);
                    continue;
                }
            }
            match pending {
                Ok(report) if current => {
                    let committed = report.commit();
                    state.observe_automatic(args, &config, provider, &committed);
                    state.apply(provider, committed, now, wall_now);
                }
                Ok(_) => state.failed(
                    provider,
                    "credentials, account selection, or provider policy changed during refresh; retrying the current selection",
                    wall_now,
                ),
                Err(error) => state.failed(provider, &error.to_string(), wall_now),
            }
        }
        state.snapshot(Instant::now(), Utc::now())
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

    fn admit(&mut self, offline: bool, now: Instant, wall_now: DateTime<Utc>) -> Vec<Provider> {
        let mut permitted = Vec::new();
        for &provider in &self.selected {
            if offline || self.circuits.entry(provider).or_default().try_acquire(now) {
                permitted.push(provider);
            } else {
                for payload in &mut self.payloads {
                    if payload.provider == provider.cli_name() {
                        mark_cached(payload, "Provider refresh is in cooldown", wall_now);
                    }
                }
            }
        }
        permitted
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

fn same_account(left: &ProviderPayload, right: &ProviderPayload) -> bool {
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

fn mark_cached(payload: &mut ProviderPayload, message: &str, now: DateTime<Utc>) {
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

fn age_observation(payload: &mut ProviderPayload, now: DateTime<Utc>) {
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
    use std::time::Duration;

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
