//! Opt-in automatic changes to caut's saved-token default. This path consumes
//! the monitor's admitted observations; it never fetches provider APIs itself.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::cli::args::UsageArgs;
use crate::cli::switch::AuditedSelection;
use crate::cli::usage::{UsageFetchReport, resolve_providers, saved_account_scopes};
use crate::core::fetch_plan::SourceMode;
use crate::core::models::{ProviderPayload, RateWindow, UsageSnapshot};
use crate::core::prediction::{
    ForecastMethod, ForecastStatus, UsageForecast, UsageForecasts, UsageHistorySample,
    forecast_payload,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::config::{AutoSwitchPolicy, Config, ENV_PROVIDERS};
use crate::storage::history::HistoryPageQuery;
use crate::storage::switches::{ForecastQuota, SwitchContext, SwitchForecast, SwitchQuota};
use crate::storage::token_accounts::{ProviderTokenAccountData, TokenAccountsFile};
use crate::storage::{AppPaths, HistoryStore, SwitchTrigger, TokenAccount, TokenAccountStore};

type AccountScopes = HashMap<(Provider, String), String>;

/// Actions only use the latest bounded, uninterrupted source/account series.
/// Reading a malformed document fails closed instead of using scalar columns.
fn action_forecast(
    payload: &ProviderPayload,
    history: &HistoryStore,
    now: DateTime<Utc>,
) -> Result<Option<UsageForecasts>> {
    let Some(account_id) = payload.selected_account_id.as_deref() else {
        return Ok(None);
    };
    if payload.cache.is_some() || super::live_used_percent(&payload.usage, now).is_none() {
        return Ok(None);
    }
    let provider = Provider::from_cli_name(&payload.provider)?;
    let account = format!("token:{account_id}");
    let observations = history.observation_page(&HistoryPageQuery {
        provider: Some(provider),
        account: Some(&account),
        from: payload.usage.updated_at - Duration::hours(6),
        // The writer guard must see observations committed after evaluation,
        // including recovery on the current account or depletion of its target.
        to: now,
        before: None,
        limit: 512,
    })?;
    let Some(latest) = observations.first() else {
        return Ok(None);
    };
    if latest.record.fetched_at > payload.usage.updated_at {
        return Err(CautError::Config(
            "Automatic selection observation was superseded by newer account history".into(),
        ));
    }
    if !latest.usage.complete
        || latest.record.source != payload.source
        || latest.record.fetched_at != payload.usage.updated_at
        || !same_observation(&payload.usage, &latest.usage.usage)
    {
        return Ok(None);
    }
    // The query is newest-first. Stop at a continuity barrier rather than
    // filtering it out and accidentally reconnecting a series A -> B -> A.
    let samples: Vec<_> = observations
        .into_iter()
        .take_while(|observation| {
            observation.usage.complete
                && observation.record.source == payload.source
                && same_identity(&payload.usage, &observation.usage.usage)
        })
        .map(|observation| UsageHistorySample {
            record: observation.record,
            usage: observation.usage,
        })
        .collect();
    let records: Vec<_> = samples.iter().map(|sample| sample.record.clone()).collect();
    Ok(forecast_payload(payload, Some(&records), &samples, now))
}

fn same_identity(current: &UsageSnapshot, previous: &UsageSnapshot) -> bool {
    current
        .identity
        .as_ref()
        .and_then(|identity| identity.account_email.as_deref())
        == previous
            .identity
            .as_ref()
            .and_then(|identity| identity.account_email.as_deref())
        && current
            .identity
            .as_ref()
            .and_then(|identity| identity.account_organization.as_deref())
            == previous
                .identity
                .as_ref()
                .and_then(|identity| identity.account_organization.as_deref())
}

fn same_observation(current: &UsageSnapshot, previous: &UsageSnapshot) -> bool {
    current.updated_at == previous.updated_at
        && current.identity == previous.identity
        && current.ordinary_usage_allowed == previous.ordinary_usage_allowed
        && current.primary == previous.primary
        && current.secondary == previous.secondary
        && current.tertiary == previous.tertiary
        && current.scoped == previous.scoped
        && current.provider_cost == previous.provider_cost
}

#[derive(Default)]
struct ForecastAssessment {
    /// Every present constraint has a measured forecast with a known reset.
    complete: bool,
    /// An expired prediction is unsafe for a replacement too.
    at_risk: bool,
    imminent: Option<SwitchForecast>,
}

enum ForecastState {
    Unknown,
    Safe,
    Expired,
    Imminent(SwitchForecast),
}

#[derive(Clone, Copy)]
struct ForecastReading<'a> {
    quota: ForecastQuota,
    label: Option<&'a str>,
    kind: Option<&'a str>,
    used_percent: f64,
    resets_at: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
    forecast: Option<&'a UsageForecast>,
}

impl<'a> ForecastReading<'a> {
    const fn window(
        quota: ForecastQuota,
        window: &'a RateWindow,
        observed_at: DateTime<Utc>,
        forecast: Option<&'a UsageForecast>,
    ) -> Self {
        Self {
            quota,
            label: None,
            kind: None,
            used_percent: window.used_percent,
            resets_at: window.resets_at,
            observed_at,
            forecast,
        }
    }

    fn state(&self, horizon: u32, now: DateTime<Utc>) -> ForecastState {
        self.checked_state(horizon, now)
            .unwrap_or(ForecastState::Unknown)
    }

    fn checked_state(&self, horizon: u32, now: DateTime<Utc>) -> Option<ForecastState> {
        let forecast = self.forecast?;
        let reset = self.resets_at?;
        let age = (now - self.observed_at).to_std().ok()?;
        if forecast.method != Some(ForecastMethod::RecentHistory)
            || age > std::time::Duration::from_secs(crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS)
            || reset <= now
            || !self.used_percent.is_finite()
            || !(0.0..100.0).contains(&self.used_percent)
        {
            return None;
        }
        let velocity = forecast.velocity_percent_per_hour?;
        if !velocity.is_finite() || velocity < 0.0 {
            return None;
        }
        if forecast.status == ForecastStatus::Sustainable
            && forecast.will_last_to_reset == Some(true)
            && forecast.time_to_limit_seconds.is_none()
        {
            if velocity == 0.0 {
                return Some(ForecastState::Safe);
            }
            let seconds = (100.0 - self.used_percent) / velocity * 3600.0;
            return predicted_time(self.observed_at, seconds)
                .filter(|at| *at >= reset)
                .map(|_| ForecastState::Safe);
        }
        if forecast.status != ForecastStatus::Exhausting
            || forecast.will_last_to_reset != Some(false)
            || velocity <= 0.0
        {
            return None;
        }
        let seconds = forecast.time_to_limit_seconds?;
        let expected = (100.0 - self.used_percent) / velocity * 3600.0;
        if !seconds.is_finite()
            || seconds <= 0.0
            || !expected.is_finite()
            || (seconds - expected).abs() > expected.abs().max(1.0) * 1e-9
        {
            return None;
        }
        let predicted = predicted_time(self.observed_at, seconds)?;
        if predicted >= reset {
            return None;
        }
        if predicted <= now {
            return Some(ForecastState::Expired);
        }
        let boundary = now.checked_add_signed(Duration::minutes(i64::from(horizon)))?;
        if predicted > boundary {
            return Some(ForecastState::Safe);
        }
        Some(ForecastState::Imminent(SwitchForecast {
            quota: self.quota,
            label: self.label.map(str::to_string),
            kind: self.kind.map(str::to_string),
            observed_at: self.observed_at,
            predicted_exhaustion_at: predicted,
            resets_at: reset,
            horizon_minutes: horizon,
            velocity_percent_per_hour: velocity,
            used_percent: self.used_percent,
        }))
    }
}

fn predicted_time(observed_at: DateTime<Utc>, seconds: f64) -> Option<DateTime<Utc>> {
    let duration = std::time::Duration::try_from_secs_f64(seconds).ok()?;
    observed_at.checked_add_signed(Duration::from_std(duration).ok()?)
}

impl ForecastAssessment {
    fn observe(&mut self, reading: ForecastReading<'_>, horizon: u32, now: DateTime<Utc>) {
        match reading.state(horizon, now) {
            ForecastState::Unknown => self.complete = false,
            ForecastState::Safe => {}
            ForecastState::Expired => {
                self.complete = false;
                self.at_risk = true;
            }
            ForecastState::Imminent(evidence) => {
                self.at_risk = true;
                if self.imminent.as_ref().is_none_or(|previous| {
                    evidence.predicted_exhaustion_at < previous.predicted_exhaustion_at
                }) {
                    self.imminent = Some(evidence);
                }
            }
        }
    }

    fn for_payload(payload: &ProviderPayload, horizon: u32, now: DateTime<Utc>) -> Self {
        let usage = &payload.usage;
        let Some(forecasts) = payload.forecasts.as_ref().filter(|forecasts| {
            forecasts.forecast_as_of == usage.updated_at
                && forecasts.history_error.is_none()
                && payload.cache.is_none()
                && (1..=1440).contains(&horizon)
        }) else {
            return Self::default();
        };
        let mut result = Self {
            complete: true,
            ..Self::default()
        };
        let mut count = 0;
        for (quota, window, forecast) in [
            (
                ForecastQuota::Primary,
                &usage.primary,
                &forecasts.primary_forecast,
            ),
            (
                ForecastQuota::Secondary,
                &usage.secondary,
                &forecasts.secondary_forecast,
            ),
            (
                ForecastQuota::Tertiary,
                &usage.tertiary,
                &forecasts.tertiary_forecast,
            ),
        ] {
            if let Some(window) = window {
                count += 1;
                result.observe(
                    ForecastReading::window(quota, window, usage.updated_at, forecast.as_ref()),
                    horizon,
                    now,
                );
            } else if forecast.is_some() {
                result.complete = false;
            }
        }
        count += usage.scoped.len();
        result.observe_scopes(payload, forecasts, horizon, now);
        if let Some(cost) = &usage.provider_cost
            && cost.limit > 0.0
        {
            count += 1;
            let forecast = forecasts
                .provider_cost_forecast
                .as_ref()
                .filter(|forecast| {
                    forecast.budget == *cost
                        && forecast.forecast_as_of == cost.updated_at
                        && cost.updated_at <= usage.updated_at
                        && forecast.sample_count >= 2
                        && forecast.reason.is_none()
                });
            result.observe(
                ForecastReading {
                    quota: ForecastQuota::ProviderCost,
                    label: cost.period.as_deref(),
                    kind: Some(&cost.currency_code),
                    used_percent: cost.used / cost.limit * 100.0,
                    resets_at: cost.resets_at,
                    observed_at: cost.updated_at,
                    forecast: forecast.map(|forecast| &forecast.forecast),
                },
                horizon,
                now,
            );
        }
        result.complete &= count > 0;
        result
    }

    fn observe_scopes(
        &mut self,
        payload: &ProviderPayload,
        forecasts: &UsageForecasts,
        horizon: u32,
        now: DateTime<Utc>,
    ) {
        let usage = &payload.usage;
        if usage.scoped.len() != forecasts.scoped_forecasts.len() {
            self.complete = false;
        }
        for scope in &usage.scoped {
            let unique = usage
                .scoped
                .iter()
                .filter(|candidate| candidate.label == scope.label && candidate.kind == scope.kind)
                .count()
                == 1;
            let mut matches = forecasts.scoped_forecasts.iter().filter(|forecast| {
                forecast.scope.label == scope.label && forecast.scope.kind == scope.kind
            });
            let forecast = matches.next().filter(|forecast| {
                unique
                    && forecast.scope == *scope
                    && forecast.forecast_as_of == usage.updated_at
                    && forecast.sample_count >= 2
                    && forecast.reason.is_none()
            });
            let forecast = forecast.filter(|_| matches.next().is_none());
            let mut reading = ForecastReading::window(
                ForecastQuota::Scoped,
                &scope.window,
                usage.updated_at,
                forecast.map(|forecast| &forecast.forecast),
            );
            reading.label = Some(&scope.label);
            reading.kind = scope.kind.as_deref();
            self.observe(reading, horizon, now);
        }
    }
}

/// Only public account labels and fixed diagnostic text leave this module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomaticOutcome {
    pub provider: &'static str,
    pub status: &'static str,
    pub message: String,
}

impl AutomaticOutcome {
    fn new(provider: Provider, status: &'static str, message: impl Into<String>) -> Self {
        Self {
            provider: provider.cli_name(),
            status,
            message: message.into(),
        }
    }

    fn switched(
        provider: Provider,
        from: &str,
        to: &str,
        forecast: Option<&SwitchForecast>,
    ) -> Self {
        let reason = forecast.map_or_else(
            || "verified quota headroom".to_string(),
            |forecast| {
                format!(
                    "measured {:?} exhaustion predicted at {} before reset {} ({}m horizon)",
                    forecast.quota,
                    forecast.predicted_exhaustion_at.to_rfc3339(),
                    forecast.resets_at.to_rfc3339(),
                    forecast.horizon_minutes,
                )
            },
        );
        Self::new(
            provider,
            "switched",
            format!("changed caut's saved default from {from} to {to} using {reason}"),
        )
    }

    pub(crate) fn log(&self) {
        eprintln!(
            "[auto-switch] {}: {}",
            self.provider,
            crate::render::safe_text(&self.message, false)
        );
    }
}

/// A configured provider never silently changes native-login monitoring into
/// saved-credential monitoring. Offline monitors may display data but cannot
/// authorize an automatic change.
pub fn validate_monitor(args: &UsageArgs, config: &Config) -> Result<()> {
    if !resolve_providers(
        args.provider.as_deref(),
        std::env::var(ENV_PROVIDERS).ok().as_deref(),
        config,
    )?
    .iter()
    .any(|provider| config.auto_switch.policy(*provider).is_some())
    {
        return Ok(());
    }
    if !args.all_accounts {
        return Err(CautError::Config(
            "Automatic saved-account selection requires explicit --all-accounts monitoring".into(),
        ));
    }
    if matches!(args.effective_source(), SourceMode::Cli | SourceMode::Local) {
        return Err(CautError::Config(
            "Automatic saved-account selection requires a source that uses saved credentials"
                .into(),
        ));
    }
    Ok(())
}

pub fn monitor_config(args: &UsageArgs) -> Result<Config> {
    let config = Config::load_for_invocation()?;
    validate_monitor(args, &config)?;
    Ok(config)
}

struct MeasuredAccount<'a> {
    credential: &'a TokenAccount,
    used: f64,
}

enum Decision<'a> {
    Healthy,
    Blocked(&'static str),
    Switch {
        current: MeasuredAccount<'a>,
        target: MeasuredAccount<'a>,
        forecast: Option<SwitchForecast>,
    },
}

fn saved_accounts_problem(data: &ProviderTokenAccountData) -> Option<&'static str> {
    if data.accounts.len() < 2 || data.active_index >= data.accounts.len() {
        return Some("at least two saved accounts and an unambiguous active index are required");
    }
    let mut ids = HashSet::new();
    let mut labels = HashSet::new();
    if data.accounts.iter().any(|account| {
        account.id.trim().is_empty()
            || !ids.insert(account.id.as_str())
            || account.label.trim().is_empty()
            || !labels.insert(account.label.trim().to_lowercase())
    }) {
        return Some("saved account identifiers and labels must be nonempty and unique");
    }
    None
}

fn decide<'a>(
    provider: Provider,
    data: &'a ProviderTokenAccountData,
    scopes: &AccountScopes,
    payloads: &'a [ProviderPayload],
    policy: &AutoSwitchPolicy,
    now: DateTime<Utc>,
) -> Decision<'a> {
    if let Some(reason) = saved_accounts_problem(data) {
        return Decision::Blocked(reason);
    }
    let mut measured = Vec::new();
    let mut forecasts = HashMap::new();
    for credential in &data.accounts {
        let matching: Vec<_> = payloads
            .iter()
            .filter(|payload| {
                payload.provider == provider.cli_name()
                    && payload.selected_account_id.as_deref() == Some(&credential.id)
            })
            .collect();
        let [payload] = matching.as_slice() else {
            if matching.len() > 1 {
                return Decision::Blocked("multiple observations claim the same saved account");
            }
            continue;
        };
        if payload.cache.is_some()
            || payload.account.as_deref() != Some(&credential.label)
            || scopes
                .get(&(provider, credential.id.clone()))
                .is_none_or(|scope| payload.observation_scope.as_ref() != Some(scope))
        {
            continue;
        }
        if let Some(used) = super::live_used_percent(&payload.usage, now) {
            measured.push(MeasuredAccount { credential, used });
            if let Some(horizon) = policy.forecast_minutes {
                forecasts.insert(
                    credential.id.as_str(),
                    ForecastAssessment::for_payload(payload, horizon, now),
                );
            }
        }
    }
    let current_id = &data.accounts[data.active_index].id;
    let Some(current_index) = measured
        .iter()
        .position(|account| &account.credential.id == current_id)
    else {
        return Decision::Blocked(
            "the active saved account has no fresh, credential-verified quota observation",
        );
    };
    let current = measured.swap_remove(current_index);
    let forecast = if current.used >= policy.threshold_percent {
        None
    } else if policy.forecast_minutes.is_some() {
        let assessment = forecasts.get(current.credential.id.as_str());
        if let Some(evidence) = assessment.and_then(|value| value.imminent.as_ref()) {
            Some(evidence.clone())
        } else if assessment.is_some_and(|value| value.complete) {
            return Decision::Healthy;
        } else {
            return Decision::Blocked(
                "the current saved account lacks complete, current measured forecast evidence",
            );
        }
    } else {
        return Decision::Healthy;
    };
    measured.sort_by(|left, right| {
        left.used
            .total_cmp(&right.used)
            .then_with(|| left.credential.id.cmp(&right.credential.id))
    });
    let Some(target) = measured.into_iter().find(|account| {
        account.used < policy.threshold_percent
            && 100.0 - account.used >= policy.minimum_remaining_percent
            && forecasts.get(account.credential.id.as_str()).map_or_else(
                || forecast.is_none(),
                |assessment| !assessment.at_risk && (forecast.is_none() || assessment.complete),
            )
    }) else {
        return Decision::Blocked(if forecast.is_some() {
            "no replacement has enough verified headroom and complete measured forecasts beyond the horizon"
        } else {
            "no replacement has enough fresh, verified quota headroom"
        });
    };
    Decision::Switch {
        current,
        target,
        forecast,
    }
}

/// Consume only this refresh's committed observations. A failed sibling or a
/// 429 blocks automation for the provider, even if other accounts succeeded.
pub fn observe(
    args: &UsageArgs,
    config: &Config,
    provider: Provider,
    report: &UsageFetchReport,
    origin: &'static str,
) -> Option<AutomaticOutcome> {
    let policy = config.auto_switch.policy(provider)?;
    if !args.all_accounts
        || args.offline
        || matches!(args.effective_source(), SourceMode::Cli | SourceMode::Local)
    {
        return None;
    }
    let outcomes: Vec<_> = report
        .outcomes
        .iter()
        .filter(|outcome| outcome.provider == provider)
        .collect();
    if outcomes.is_empty()
        || outcomes
            .iter()
            .any(|outcome| outcome.error.is_some() || outcome.snapshot_id.is_none())
        || !report.results.errors.is_empty()
    {
        return Some(AutomaticOutcome::new(
            provider,
            "blocked",
            "automatic selection requires a committed provider refresh without failed accounts",
        ));
    }
    let paths = AppPaths::new();
    let result = AutomaticSelection {
        args,
        config,
        provider,
        payloads: &report.results.payloads,
        policy,
        origin,
        token_path: &paths.token_accounts_file(),
        history_path: &paths.history_db_file(),
    }
    .apply();
    Some(result.unwrap_or_else(|error| {
        AutomaticOutcome::new(
            provider,
            "blocked",
            format!(
                "automatic selection could not verify configuration, credentials, or audit storage ({})",
                error.error_code()
            ),
        )
    }))
}

struct AutomaticSelection<'a> {
    args: &'a UsageArgs,
    config: &'a Config,
    provider: Provider,
    payloads: &'a [ProviderPayload],
    policy: &'a AutoSwitchPolicy,
    origin: &'static str,
    token_path: &'a Path,
    history_path: &'a Path,
}

impl AutomaticSelection<'_> {
    fn apply(&self) -> Result<AutomaticOutcome> {
        let Self {
            args,
            config,
            provider,
            payloads,
            policy,
            token_path,
            history_path,
            ..
        } = *self;
        let store = TokenAccountStore::load(token_path)?;
        let before_file = store.data().clone();
        let Some(before) = before_file.providers.get(provider.cli_name()) else {
            return Ok(AutomaticOutcome::new(
                provider,
                "blocked",
                "no saved accounts are configured",
            ));
        };
        let mut selected_args = args.clone();
        selected_args.provider = Some(provider.cli_name().to_string());
        let scopes = saved_account_scopes(&selected_args, config, store)?;
        let now = Utc::now();
        let payloads = self.prepared_payloads(payloads, now)?;
        let decision = decide(provider, before, &scopes, &payloads, policy, now);
        let (current, target, forecast) = match decision {
            Decision::Healthy => {
                return Ok(AutomaticOutcome::new(
                    provider,
                    "healthy",
                    "the current saved account has not met an automatic switch condition",
                ));
            }
            Decision::Blocked(reason) => {
                return Ok(AutomaticOutcome::new(provider, "blocked", reason));
            }
            Decision::Switch {
                current,
                target,
                forecast,
            } => (current, target, forecast),
        };
        let selection = AuditedSelection {
            token_path,
            history_path,
            provider,
            requested_label: Some(&target.credential.label),
            context: self.switch_context(&current, &target, forecast.as_ref()),
        };
        let blocked = Cell::new(None);
        let applied = selection.try_apply_guarded(
            |locked| {
                self.guard(
                    locked,
                    &before_file,
                    &target.credential.id,
                    forecast.as_ref(),
                    &blocked,
                )
            },
            |store| store.set_active(provider, &target.credential.label),
            || {
                self.verify_evidence(
                    &before_file,
                    &target.credential.id,
                    forecast.as_ref(),
                    &blocked,
                )
            },
            // The committed all-account refresh already published each
            // account's prompt cache. Readers resolve the new default by ID.
            || {},
        );
        if let Some(reason) = blocked.get() {
            return Ok(AutomaticOutcome::new(provider, "blocked", reason));
        }
        if applied?.is_none() {
            return Ok(AutomaticOutcome::new(
                provider,
                "blocked",
                "the saved-account writer is busy; retrying on the next normal refresh",
            ));
        }
        Ok(AutomaticOutcome::switched(
            provider,
            &current.credential.label,
            &target.credential.label,
            forecast.as_ref(),
        ))
    }

    fn switch_context(
        &self,
        current: &MeasuredAccount<'_>,
        target: &MeasuredAccount<'_>,
        forecast: Option<&SwitchForecast>,
    ) -> SwitchContext {
        SwitchContext {
            origin: self.origin,
            operation: "automatic_rotate",
            trigger: if forecast.is_some() {
                SwitchTrigger::Forecast
            } else {
                SwitchTrigger::Threshold
            },
            quota: Some(SwitchQuota {
                minimum_remaining: self.policy.minimum_remaining_percent,
                from_used: Some(current.used),
                to_remaining: Some((100.0 - target.used).max(0.0)),
                forecast: forecast.cloned(),
            }),
        }
    }

    fn prepared_payloads<'a>(
        &self,
        payloads: &'a [ProviderPayload],
        now: DateTime<Utc>,
    ) -> Result<Cow<'a, [ProviderPayload]>> {
        if self.policy.forecast_minutes.is_none() {
            return Ok(Cow::Borrowed(payloads));
        }
        let history = HistoryStore::open_read_only(self.history_path)?;
        let mut prepared = payloads.to_vec();
        for payload in &mut prepared {
            // Never trust a display forecast across a changed source or account.
            // A missing store leaves forecasts unavailable; threshold-based
            // rotation still has its existing measured-quota prerequisites.
            payload.forecasts = history
                .as_ref()
                .map(|history| action_forecast(payload, history, now))
                .transpose()?
                .flatten();
        }
        Ok(Cow::Owned(prepared))
    }

    fn guard(
        &self,
        locked: &TokenAccountStore,
        before: &TokenAccountsFile,
        target_id: &str,
        forecast: Option<&SwitchForecast>,
        blocked: &Cell<Option<&'static str>>,
    ) -> Result<()> {
        if locked.data() != before {
            blocked.set(Some(
                "saved credentials or account selection changed during evaluation",
            ));
            return Err(CautError::Config(
                "Automatic selection changed during evaluation".into(),
            ));
        }
        let history = HistoryStore::open(self.history_path)?;
        if let Some(reason) = history.switch_history().automatic_switch_blocker(
            self.provider,
            Utc::now(),
            self.policy.cooldown_seconds,
            self.policy.max_switches_per_hour,
        )? {
            blocked.set(Some(reason));
            return Err(CautError::Config(
                "Automatic selection is blocked by switch history".into(),
            ));
        }
        self.verify_evidence(before, target_id, forecast, blocked)
    }

    fn verify_evidence(
        &self,
        before: &TokenAccountsFile,
        target_id: &str,
        forecast: Option<&SwitchForecast>,
        blocked: &Cell<Option<&'static str>>,
    ) -> Result<()> {
        let current_config = monitor_config(self.args)?;
        if current_config.auto_switch.policy(self.provider) != Some(self.policy)
            || !resolve_providers(
                self.args.provider.as_deref(),
                std::env::var(ENV_PROVIDERS).ok().as_deref(),
                &current_config,
            )?
            .contains(&self.provider)
        {
            blocked.set(Some(
                "configuration or monitored provider selection changed during evaluation",
            ));
            return Err(CautError::Config(
                "Automatic selection changed during evaluation".into(),
            ));
        }
        let fresh = TokenAccountStore::load(self.token_path)?;
        if fresh.data() != before {
            blocked.set(Some(
                "saved credentials changed outside the token writer lock",
            ));
            return Err(CautError::Config(
                "Automatic selection credentials changed".into(),
            ));
        }
        let before = before
            .providers
            .get(self.provider.cli_name())
            .ok_or_else(|| CautError::Config("Automatic selection account disappeared".into()))?;
        let mut selected_args = self.args.clone();
        selected_args.provider = Some(self.provider.cli_name().to_string());
        let scopes = saved_account_scopes(&selected_args, &current_config, fresh)?;
        let now = Utc::now();
        let payloads = self.prepared_payloads(self.payloads, now)?;
        if !matches!(
            decide(self.provider, before, &scopes, &payloads, self.policy, now),
            Decision::Switch {
                target: verified,
                forecast: verified_forecast,
                ..
            } if verified.credential.id == target_id && verified_forecast.as_ref() == forecast
        ) {
            blocked.set(Some(
                "quota evidence expired or changed before the selection could be committed",
            ));
            return Err(CautError::Config(
                "Automatic selection evidence changed".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::usage::{ProviderFetchResult, UsageResults};
    use crate::core::models::{
        ProviderCostSnapshot, ProviderIdentity, ScopedWindow, UsageCacheInfo,
    };
    use crate::core::prediction::{ProviderCostForecast, ScopedQuotaForecast};
    use crate::storage::SnapshotTrigger;
    use crate::test_utils::make_test_provider_payload_minimal;

    struct Fixture {
        data: ProviderTokenAccountData,
        scopes: AccountScopes,
        payloads: Vec<ProviderPayload>,
        policy: AutoSwitchPolicy,
        now: DateTime<Utc>,
    }

    impl Fixture {
        fn new(current_used: f64, spare_used: f64) -> Self {
            let now = Utc::now();
            let accounts = vec![
                TokenAccount::new("current", "private-current-token"),
                TokenAccount::new("spare", "private-spare-token"),
            ];
            let mut scopes = HashMap::new();
            let payloads = accounts
                .iter()
                .zip([current_used, spare_used])
                .map(|(account, used)| {
                    let mut payload = make_test_provider_payload_minimal("zai", "api");
                    let scope = format!("verified-{}", account.id);
                    scopes.insert((Provider::Zai, account.id.clone()), scope.clone());
                    payload.account = Some(account.label.clone());
                    payload.selected_account_id = Some(account.id.clone());
                    payload.observation_scope = Some(scope);
                    payload.usage = UsageSnapshot::new(RateWindow::new(used));
                    payload.usage.updated_at = now;
                    payload
                })
                .collect();
            Self {
                data: ProviderTokenAccountData {
                    accounts,
                    ..Default::default()
                },
                scopes,
                payloads,
                policy: AutoSwitchPolicy {
                    enabled: true,
                    ..Default::default()
                },
                now,
            }
        }

        fn decision(&self) -> Decision<'_> {
            decide(
                Provider::Zai,
                &self.data,
                &self.scopes,
                &self.payloads,
                &self.policy,
                self.now,
            )
        }

        fn enable_forecasts(&mut self) {
            self.policy.forecast_minutes = Some(5);
            for payload in &mut self.payloads {
                payload.usage.primary.as_mut().unwrap().resets_at =
                    Some(self.now + Duration::hours(1));
                payload.forecasts = Some(UsageForecasts {
                    forecast_as_of: self.now,
                    primary_forecast: Some(sustainable()),
                    secondary_forecast: None,
                    tertiary_forecast: None,
                    scoped_forecasts: Vec::new(),
                    provider_cost_forecast: None,
                    history_error: None,
                });
            }
        }

        fn primary_exhausts(&mut self, index: usize, seconds: f64) {
            let payload = &mut self.payloads[index];
            payload.forecasts.as_mut().unwrap().primary_forecast = Some(exhausting(
                payload.usage.primary.as_ref().unwrap().used_percent,
                seconds,
            ));
        }

        fn add_forecast_constraint(&mut self, quota: ForecastQuota) {
            for (index, payload) in self.payloads.iter_mut().enumerate() {
                let used = if index == 0 { 60.0 } else { 10.0 };
                let forecast = if index == 0 {
                    exhausting(used, 120.0)
                } else {
                    sustainable()
                };
                let window = RateWindow {
                    resets_at: Some(self.now + Duration::hours(1)),
                    ..RateWindow::new(used)
                };
                let forecasts = payload.forecasts.as_mut().unwrap();
                match quota {
                    ForecastQuota::Primary => {
                        payload.usage.primary = Some(window);
                        forecasts.primary_forecast = Some(forecast);
                    }
                    ForecastQuota::Secondary => {
                        payload.usage.secondary = Some(window);
                        forecasts.secondary_forecast = Some(forecast);
                    }
                    ForecastQuota::Tertiary => {
                        payload.usage.tertiary = Some(window);
                        forecasts.tertiary_forecast = Some(forecast);
                    }
                    ForecastQuota::Scoped => {
                        let scope = ScopedWindow {
                            label: "Fable".into(),
                            kind: Some("weekly_scoped".into()),
                            severity: None,
                            is_active: false,
                            window,
                        };
                        payload.usage.scoped.push(scope.clone());
                        forecasts.scoped_forecasts.push(ScopedQuotaForecast {
                            scope,
                            forecast_as_of: self.now,
                            sample_count: 2,
                            forecast,
                            reason: None,
                        });
                    }
                    ForecastQuota::ProviderCost => {
                        let budget = ProviderCostSnapshot {
                            used,
                            limit: 100.0,
                            currency_code: "USD".into(),
                            period: Some("Monthly".into()),
                            resets_at: window.resets_at,
                            updated_at: self.now,
                        };
                        payload.usage.provider_cost = Some(budget.clone());
                        forecasts.provider_cost_forecast = Some(ProviderCostForecast {
                            budget,
                            forecast_as_of: self.now,
                            sample_count: 2,
                            velocity_units_per_hour: forecast.velocity_percent_per_hour,
                            forecast,
                            reason: None,
                        });
                    }
                }
            }
        }
    }

    fn sustainable() -> UsageForecast {
        UsageForecast {
            status: ForecastStatus::Sustainable,
            method: Some(ForecastMethod::RecentHistory),
            velocity_percent_per_hour: Some(0.0),
            time_to_limit_seconds: None,
            will_last_to_reset: Some(true),
            historical_range: None,
        }
    }

    fn exhausting(used: f64, seconds: f64) -> UsageForecast {
        UsageForecast {
            status: ForecastStatus::Exhausting,
            method: Some(ForecastMethod::RecentHistory),
            velocity_percent_per_hour: Some((100.0 - used) / seconds * 3600.0),
            time_to_limit_seconds: Some(seconds),
            will_last_to_reset: Some(false),
            historical_range: None,
        }
    }

    fn record(history: &HistoryStore, payload: &ProviderPayload) -> i64 {
        history
            .record_fetch(
                payload,
                SnapshotTrigger::Periodic,
                payload.selected_account_id.as_deref(),
                None,
            )
            .unwrap()
    }

    #[test]
    fn forecast_rotation_is_opt_in_and_threshold_switches_keep_their_trigger() {
        let mut fixture = Fixture::new(60.0, 10.0);
        fixture.enable_forecasts();
        fixture.primary_exhausts(0, 120.0);
        let Decision::Switch {
            current,
            target,
            forecast: Some(evidence),
        } = fixture.decision()
        else {
            panic!("a measured two-minute depletion should rotate before the percentage threshold");
        };
        assert_eq!(current.credential.label, "current");
        assert_eq!(target.credential.label, "spare");
        assert_eq!(evidence.quota, ForecastQuota::Primary);
        assert_eq!(evidence.observed_at, fixture.now);
        assert_eq!(
            evidence.predicted_exhaustion_at,
            fixture.now + Duration::minutes(2)
        );
        assert_eq!(evidence.horizon_minutes, 5);

        fixture.policy.forecast_minutes = None;
        assert!(matches!(fixture.decision(), Decision::Healthy));
        fixture.policy.forecast_minutes = Some(5);
        fixture.payloads[0]
            .usage
            .primary
            .as_mut()
            .unwrap()
            .used_percent = 95.0;
        fixture.payloads[1].forecasts = None;
        assert!(matches!(
            fixture.decision(),
            Decision::Switch { forecast: None, .. }
        ));
    }

    #[test]
    fn every_measured_quota_can_authorize_a_forecast_switch() {
        for quota in [
            ForecastQuota::Primary,
            ForecastQuota::Secondary,
            ForecastQuota::Tertiary,
            ForecastQuota::Scoped,
            ForecastQuota::ProviderCost,
        ] {
            let mut fixture = Fixture::new(10.0, 10.0);
            fixture.enable_forecasts();
            fixture.add_forecast_constraint(quota);
            let Decision::Switch {
                forecast: Some(evidence),
                ..
            } = fixture.decision()
            else {
                panic!("{quota:?} should authorize a measured forecast switch");
            };
            assert_eq!(evidence.quota, quota);
            assert_eq!(evidence.used_percent, 60.0);
            assert_eq!(
                evidence.predicted_exhaustion_at,
                fixture.now + Duration::minutes(2)
            );
            if quota == ForecastQuota::Scoped {
                assert_eq!(evidence.label.as_deref(), Some("Fable"));
                assert_eq!(evidence.kind.as_deref(), Some("weekly_scoped"));
            }
        }
    }

    #[test]
    fn forecast_rotation_rejects_unknown_pace_or_inconsistent_evidence() {
        for invalid in [
            "missing",
            "wrong_as_of",
            "history_error",
            "pace",
            "missing_reset",
            "reset_first",
            "invalid_eta",
            "wrong_eta",
            "invalid_velocity",
            "sustainable",
        ] {
            let mut fixture = Fixture::new(60.0, 10.0);
            fixture.enable_forecasts();
            fixture.primary_exhausts(0, 120.0);
            let payload = &mut fixture.payloads[0];
            if invalid == "missing" {
                payload.forecasts = None;
            } else {
                let forecasts = payload.forecasts.as_mut().unwrap();
                let forecast = forecasts.primary_forecast.as_mut().unwrap();
                match invalid {
                    "wrong_as_of" => forecasts.forecast_as_of -= Duration::seconds(1),
                    "history_error" => forecasts.history_error = Some("damaged history".into()),
                    "pace" => forecast.method = Some(ForecastMethod::WindowPace),
                    "missing_reset" => payload.usage.primary.as_mut().unwrap().resets_at = None,
                    "reset_first" => {
                        payload.usage.primary.as_mut().unwrap().resets_at =
                            Some(fixture.now + Duration::seconds(90));
                    }
                    "invalid_eta" => forecast.time_to_limit_seconds = Some(f64::NAN),
                    "wrong_eta" => forecast.time_to_limit_seconds = Some(60.0),
                    "invalid_velocity" => forecast.velocity_percent_per_hour = Some(f64::INFINITY),
                    "sustainable" => *forecast = sustainable(),
                    _ => unreachable!(),
                }
            }
            assert!(
                !matches!(fixture.decision(), Decision::Switch { .. }),
                "{invalid}"
            );
        }
    }

    #[test]
    fn replacement_needs_complete_forecasts_and_cannot_be_near_or_past_depletion() {
        let mut fixture = Fixture::new(60.0, 1.0);
        fixture.enable_forecasts();
        fixture.primary_exhausts(0, 120.0);
        fixture.primary_exhausts(1, 60.0);
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));
        fixture.now += Duration::seconds(61);
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));
        fixture.payloads[1].forecasts = None;
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));

        let mut fixture = Fixture::new(60.0, 1.0);
        fixture.enable_forecasts();
        fixture.primary_exhausts(0, 120.0);
        fixture.payloads[1].usage.secondary = Some(RateWindow {
            resets_at: Some(fixture.now + Duration::hours(1)),
            ..RateWindow::new(1.0)
        });
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));
        fixture.payloads[1]
            .forecasts
            .as_mut()
            .unwrap()
            .secondary_forecast = Some(sustainable());
        assert!(matches!(fixture.decision(), Decision::Switch { .. }));
        fixture.now += Duration::seconds(120);
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));
    }

    #[test]
    fn named_and_spending_forecasts_must_match_the_current_measurement_exactly() {
        for quota in [ForecastQuota::Scoped, ForecastQuota::ProviderCost] {
            for invalid in ["identity", "time", "value", "samples", "duplicate"] {
                let mut fixture = Fixture::new(10.0, 10.0);
                fixture.enable_forecasts();
                fixture.add_forecast_constraint(quota);
                let forecasts = fixture.payloads[0].forecasts.as_mut().unwrap();
                match quota {
                    ForecastQuota::Scoped => {
                        let forecast = &mut forecasts.scoped_forecasts[0];
                        match invalid {
                            "identity" => forecast.scope.label = "different model".into(),
                            "time" => forecast.forecast_as_of -= Duration::seconds(1),
                            "value" => forecast.scope.window.used_percent = 5.0,
                            "samples" => forecast.sample_count = 1,
                            "duplicate" => forecasts
                                .scoped_forecasts
                                .push(forecasts.scoped_forecasts[0].clone()),
                            _ => unreachable!(),
                        }
                    }
                    ForecastQuota::ProviderCost => {
                        let forecast = forecasts.provider_cost_forecast.as_mut().unwrap();
                        match invalid {
                            "identity" => forecast.budget.currency_code = "EUR".into(),
                            "time" => forecast.forecast_as_of -= Duration::seconds(1),
                            "value" => forecast.budget.limit = 200.0,
                            "samples" => forecast.sample_count = 1,
                            "duplicate" => forecast.reason = Some(
                                crate::core::prediction::AdditionalForecastReason::InvalidBudget,
                            ),
                            _ => unreachable!(),
                        }
                    }
                    _ => unreachable!(),
                }
                assert!(
                    !matches!(fixture.decision(), Decision::Switch { .. }),
                    "{quota:?}: {invalid}"
                );
            }
        }
    }

    #[test]
    fn action_history_uses_only_the_uninterrupted_current_source_and_identity() {
        for barrier in ["none", "source", "identity", "other_account"] {
            let history = HistoryStore::open_in_memory().unwrap();
            let mut fixture = Fixture::new(60.0, 10.0);
            fixture.enable_forecasts();
            for payload in &mut fixture.payloads {
                payload.usage.identity = Some(ProviderIdentity {
                    account_email: Some("observed@example.com".into()),
                    ..Default::default()
                });
            }
            for (index, payload) in fixture.payloads.iter().enumerate() {
                let mut previous = payload.clone();
                previous.usage.updated_at -= Duration::minutes(1);
                if index == 0 {
                    previous.usage.primary.as_mut().unwrap().used_percent = 50.0;
                    if barrier == "other_account" {
                        previous.selected_account_id = Some("different-token-id".into());
                    }
                }
                record(&history, &previous);
                if index == 0 && matches!(barrier, "source" | "identity") {
                    previous.usage.updated_at += Duration::seconds(30);
                    previous.usage.primary.as_mut().unwrap().used_percent = 55.0;
                    if barrier == "source" {
                        previous.source = "web".into();
                    } else {
                        previous.usage.identity.as_mut().unwrap().account_email =
                            Some("another@example.com".into());
                    }
                    record(&history, &previous);
                }
                record(&history, payload);
            }
            for payload in &mut fixture.payloads {
                payload.forecasts = action_forecast(payload, &history, fixture.now).unwrap();
            }
            if barrier == "none" {
                assert!(matches!(
                    fixture.decision(),
                    Decision::Switch {
                        forecast: Some(_),
                        ..
                    }
                ));
            } else {
                assert!(
                    !matches!(fixture.decision(), Decision::Switch { .. }),
                    "{barrier}"
                );
            }
        }
    }

    #[test]
    fn action_history_requires_the_exact_committed_observation_and_rejects_corrupt_documents() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let history = HistoryStore::open(&path).unwrap();
        let mut fixture = Fixture::new(60.0, 10.0);
        fixture.enable_forecasts();
        let payload = &fixture.payloads[0];
        assert!(
            action_forecast(payload, &history, fixture.now)
                .unwrap()
                .is_none()
        );
        record(&history, payload);
        let mut changed = payload.clone();
        changed.usage.primary.as_mut().unwrap().used_percent = 70.0;
        assert!(
            action_forecast(&changed, &history, fixture.now)
                .unwrap()
                .is_none()
        );
        changed = payload.clone();
        changed.source = "web".into();
        assert!(
            action_forecast(&changed, &history, fixture.now)
                .unwrap()
                .is_none()
        );

        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute("UPDATE usage_snapshots SET usage_json = '{'", [])
            .unwrap();
        assert!(action_forecast(payload, &history, fixture.now).is_err());
    }

    #[test]
    fn forecast_guard_rejects_newer_current_or_target_history() {
        for index in 0..2 {
            for change in ["quota", "reset", "incomplete", "corrupt"] {
                let directory = tempfile::tempdir().unwrap();
                let history_path = directory.path().join("history.sqlite");
                let token_path = directory.path().join("tokens.json");
                let history = HistoryStore::open(&history_path).unwrap();
                let mut fixture = Fixture::new(60.0, 10.0);
                fixture.enable_forecasts();
                for (position, payload) in fixture.payloads.iter().enumerate() {
                    let mut previous = payload.clone();
                    previous.usage.updated_at -= Duration::minutes(1);
                    if position == 0 {
                        previous.usage.primary.as_mut().unwrap().used_percent = 50.0;
                    }
                    record(&history, &previous);
                    record(&history, payload);
                }
                let args = UsageArgs::default();
                let config = Config::default();
                let selection = AutomaticSelection {
                    args: &args,
                    config: &config,
                    provider: Provider::Zai,
                    payloads: &fixture.payloads,
                    policy: &fixture.policy,
                    origin: "test",
                    token_path: &token_path,
                    history_path: &history_path,
                };
                let prepared = selection
                    .prepared_payloads(&fixture.payloads, fixture.now)
                    .unwrap();
                assert!(matches!(
                    decide(
                        Provider::Zai,
                        &fixture.data,
                        &fixture.scopes,
                        &prepared,
                        &fixture.policy,
                        fixture.now,
                    ),
                    Decision::Switch {
                        forecast: Some(_),
                        ..
                    }
                ));

                let guard_at = fixture.now + Duration::seconds(1);
                let mut newer = fixture.payloads[index].clone();
                newer.usage.updated_at = guard_at;
                if change == "quota" {
                    newer.usage.primary.as_mut().unwrap().used_percent =
                        if index == 0 { 10.0 } else { 99.0 };
                } else if change == "reset" {
                    newer.usage.primary.as_mut().unwrap().resets_at =
                        Some(guard_at + Duration::hours(2));
                }
                let id = record(&history, &newer);
                if matches!(change, "incomplete" | "corrupt") {
                    let document = (change == "corrupt").then_some("{");
                    rusqlite::Connection::open(&history_path)
                        .unwrap()
                        .execute(
                            "UPDATE usage_snapshots SET usage_json = ?1 WHERE id = ?2",
                            rusqlite::params![document, id],
                        )
                        .unwrap();
                }
                // This is the same preparation rerun under the token writer
                // guard and again immediately before publishing its mutation.
                assert!(
                    selection
                        .prepared_payloads(&fixture.payloads, guard_at)
                        .is_err(),
                    "account {index}, newer {change} evidence"
                );
            }
        }
    }

    #[test]
    fn automatic_selection_preserves_healthy_current_and_requires_replacement_headroom() {
        assert!(matches!(
            Fixture::new(89.9, 0.0).decision(),
            Decision::Healthy
        ));
        let fixture = Fixture::new(90.0, 80.0);
        let Decision::Switch {
            current, target, ..
        } = fixture.decision()
        else {
            panic!("an exhausted account has a verified replacement at the headroom boundary");
        };
        assert_eq!(current.credential.label, "current");
        assert_eq!(target.credential.label, "spare");
        assert_eq!(current.used, 90.0);
        assert_eq!(target.used, 80.0);
        assert!(matches!(
            Fixture::new(95.0, 80.01).decision(),
            Decision::Blocked(_)
        ));
        let mut fixture = Fixture::new(1.0, 1.0);
        fixture.payloads[0].usage.secondary = Some(RateWindow::new(95.0));
        fixture.payloads[1].usage.secondary = Some(RateWindow::new(85.0));
        assert!(matches!(fixture.decision(), Decision::Blocked(_)));
        fixture.payloads[1].usage.secondary = Some(RateWindow::new(80.0));
        assert!(matches!(fixture.decision(), Decision::Switch { .. }));
    }

    #[test]
    fn automatic_selection_requires_fresh_verified_current_and_replacement() {
        for index in [0, 1] {
            for invalid in [
                "cached",
                "wrong_id",
                "wrong_label",
                "changed_scope",
                "missing_scope",
                "wrong_provider",
                "stale",
                "future",
                "expired_reset",
                "denied",
                "invalid_quota",
            ] {
                let mut fixture = Fixture::new(95.0, 10.0);
                let payload = &mut fixture.payloads[index];
                match invalid {
                    "cached" => {
                        payload.cache = Some(UsageCacheInfo {
                            cached_at: fixture.now,
                            age_seconds: 0,
                            stale: false,
                            reason: "fallback".into(),
                            fetch_error: None,
                        });
                    }
                    "wrong_id" => payload.selected_account_id = Some("other".into()),
                    "wrong_label" => payload.account = Some("other".into()),
                    "changed_scope" => payload.observation_scope = Some("old-credential".into()),
                    "missing_scope" => payload.observation_scope = None,
                    "wrong_provider" => payload.provider = "claude".into(),
                    "stale" => payload.usage.updated_at = fixture.now - chrono::Duration::hours(2),
                    "future" => {
                        payload.usage.updated_at = fixture.now + chrono::Duration::nanoseconds(1);
                    }
                    "expired_reset" => {
                        payload.usage.primary.as_mut().unwrap().resets_at = Some(fixture.now);
                    }
                    "denied" => payload.usage.ordinary_usage_allowed = Some(false),
                    "invalid_quota" => {
                        payload.usage.primary.as_mut().unwrap().used_percent = f64::NAN;
                    }
                    _ => unreachable!(),
                }
                assert!(
                    matches!(fixture.decision(), Decision::Blocked(_)),
                    "{index}: {invalid}"
                );
            }
        }
    }

    #[test]
    fn automatic_selection_rejects_ambiguous_store_and_duplicate_observations() {
        for invalid in [
            "active_index",
            "duplicate_id",
            "duplicate_label",
            "duplicate_observation",
        ] {
            let mut fixture = Fixture::new(95.0, 10.0);
            match invalid {
                "active_index" => fixture.data.active_index = 2,
                "duplicate_id" => fixture.data.accounts[1].id = fixture.data.accounts[0].id.clone(),
                "duplicate_label" => fixture.data.accounts[1].label = " CURRENT ".into(),
                "duplicate_observation" => fixture.payloads.push(fixture.payloads[1].clone()),
                _ => unreachable!(),
            }
            assert!(
                matches!(fixture.decision(), Decision::Blocked(_)),
                "{invalid}"
            );
        }
    }

    #[test]
    fn automatic_observation_cannot_use_failed_partial_or_offline_refreshes() {
        let mut config = Config::default();
        config.auto_switch.providers.insert(
            "zai".into(),
            AutoSwitchPolicy {
                enabled: true,
                ..Default::default()
            },
        );
        let mut args = UsageArgs {
            all_accounts: true,
            ..Default::default()
        };
        let mut report = UsageFetchReport {
            results: UsageResults {
                payloads: Vec::new(),
                errors: Vec::new(),
            },
            outcomes: Vec::new(),
        };
        assert_eq!(
            observe(&args, &config, Provider::Zai, &report, "watch")
                .unwrap()
                .status,
            "blocked"
        );
        report.outcomes.push(ProviderFetchResult {
            provider: Provider::Zai,
            snapshot_id: None,
            error: Some(CautError::RateLimited {
                provider: "zai".into(),
                retry_after: Some(std::time::Duration::from_secs(60)),
                message: "fixture rate limit".into(),
            }),
        });
        let blocked = observe(&args, &config, Provider::Zai, &report, "watch").unwrap();
        assert_eq!(blocked.status, "blocked");
        assert!(blocked.message.contains("without failed accounts"));
        report.outcomes[0].error = None;
        let uncommitted = observe(&args, &config, Provider::Zai, &report, "watch").unwrap();
        assert_eq!(uncommitted.status, "blocked");
        assert!(uncommitted.message.contains("committed provider refresh"));
        report.outcomes[0].snapshot_id = Some(1);
        report
            .results
            .errors
            .push("private audit-storage details".into());
        let blocked = observe(&args, &config, Provider::Zai, &report, "watch").unwrap();
        assert_eq!(blocked.status, "blocked");
        assert!(!blocked.message.contains("private"));
        args.offline = true;
        assert!(observe(&args, &config, Provider::Zai, &report, "watch").is_none());
        args.offline = false;
        args.all_accounts = false;
        assert!(observe(&args, &config, Provider::Zai, &report, "watch").is_none());
    }
}
