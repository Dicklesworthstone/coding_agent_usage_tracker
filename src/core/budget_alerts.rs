//! Durable budget transitions from evaluated cost and quota evidence.
//!
//! Detection never scans credentials or converts provider quota into dollars.
//! Unknown evidence does not rearm a previously reached threshold. Only an
//! observed recovery, a changed limit, or a new period does that.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::budget_status::{
    BudgetHealth, BudgetReport, CostBudgetStatus, CostPeriod, QuotaBudgetStatus, QuotaEvidence,
};
use super::provider::Provider;
use super::quota_alerts::AlertOrigin;
use crate::error::{CautError, Result};
use crate::storage::HistoryStore;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

/// The observed condition that caused a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BudgetAlertHealth {
    Warning,
    Exceeded,
    Unknown,
}

impl BudgetAlertHealth {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Exceeded => "exceeded",
            Self::Unknown => "unknown",
        }
    }
}

/// A calendar cost period or an explicitly matched provider quota duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BudgetAlertPeriod {
    Daily,
    Weekly,
    Monthly,
}

impl BudgetAlertPeriod {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }
}

impl From<CostPeriod> for BudgetAlertPeriod {
    fn from(period: CostPeriod) -> Self {
        match period {
            CostPeriod::Daily => Self::Daily,
            CostPeriod::Weekly => Self::Weekly,
            CostPeriod::Monthly => Self::Monthly,
        }
    }
}

/// Safe, typed reasons a saved quota can or cannot establish current usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BudgetQuotaEvidence {
    Current,
    MissingObservation,
    MissingWindow,
    IncompleteObservation,
    Stale,
    ResetPassed,
    FutureObservation,
    InvalidMeasurement,
    HistoryUnavailable,
}

impl BudgetQuotaEvidence {
    const fn description(self) -> &'static str {
        match self {
            Self::Current => "current observation",
            Self::MissingObservation => "no saved account observation",
            Self::MissingWindow => "no matching quota window",
            Self::IncompleteObservation => "incomplete quota observation",
            Self::Stale => "observation is stale",
            Self::ResetPassed => "reported quota reset has passed",
            Self::FutureObservation => "observation is dated in the future",
            Self::InvalidMeasurement => "invalid observed quota percentage",
            Self::HistoryUnavailable => "account history is unreadable",
        }
    }
}

impl From<QuotaEvidence> for BudgetQuotaEvidence {
    fn from(evidence: QuotaEvidence) -> Self {
        match evidence {
            QuotaEvidence::Current => Self::Current,
            QuotaEvidence::MissingObservation => Self::MissingObservation,
            QuotaEvidence::MissingWindow => Self::MissingWindow,
            QuotaEvidence::IncompleteObservation => Self::IncompleteObservation,
            QuotaEvidence::Stale => Self::Stale,
            QuotaEvidence::ResetPassed => Self::ResetPassed,
            QuotaEvidence::FutureObservation => Self::FutureObservation,
            QuotaEvidence::InvalidMeasurement => Self::InvalidMeasurement,
            QuotaEvidence::HistoryUnavailable => Self::HistoryUnavailable,
        }
    }
}

/// API-rate dollar estimates retain the distinction between a known lower
/// bound and a complete total. Model names and scanner diagnostics are omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CostBudgetAlert {
    pub period: BudgetAlertPeriod,
    pub start_inclusive: DateTime<FixedOffset>,
    pub resets_at: DateTime<FixedOffset>,
    pub limit_usd: f64,
    pub known_cost_usd: f64,
    pub spent_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub percent_used: Option<f64>,
    pub known_percent_used: Option<f64>,
    pub coverage_complete: bool,
    pub priced_responses: usize,
    pub unpriced_responses: usize,
    pub undated_responses: usize,
    pub log_files: usize,
    pub reached_threshold_percent: Option<u8>,
}

/// Quota percentages are provider measurements, never dollar amounts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaBudgetAlert {
    pub period: BudgetAlertPeriod,
    pub limit_percent: f64,
    pub observed_used_percent: Option<f64>,
    pub observed_at: Option<DateTime<Utc>>,
    pub resets_at: Option<DateTime<Utc>>,
    pub window_minutes: i32,
    pub window: Option<String>,
    pub scope: Option<String>,
    pub evidence: BudgetQuotaEvidence,
    pub reached_threshold_percent: Option<u8>,
}

/// Tagged details prevent dollar budgets and provider quotas being confused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BudgetAlertDetails {
    Cost(CostBudgetAlert),
    Quota(QuotaBudgetAlert),
}

/// One committed budget detection.
///
/// The ID is stable for this saved event and can be used by delivery consumers
/// for deduplication. Private identity hashes and
/// budget configuration paths are never part of this document.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BudgetAlert {
    pub event_id: String,
    pub provider: Option<String>,
    /// Populated only for an aggregate cost budget, in canonical sorted order.
    pub providers: Vec<String>,
    pub account: Option<String>,
    pub health: BudgetAlertHealth,
    pub details: BudgetAlertDetails,
}

impl BudgetAlert {
    /// Stable event category for notification consumers.
    #[must_use]
    pub const fn event_name(&self) -> &'static str {
        if matches!(self.health, BudgetAlertHealth::Unknown) {
            "budget.unknown"
        } else {
            "budget.threshold"
        }
    }

    /// Whether confirmed budget usage has exceeded the configured limit.
    #[must_use]
    pub const fn is_critical(&self) -> bool {
        matches!(self.health, BudgetAlertHealth::Exceeded)
    }

    /// Describe the detection with explicit units and evidence quality.
    #[must_use]
    pub fn message(&self) -> String {
        let provider = self.provider.as_ref().map_or_else(
            || format!("aggregate ({})", self.providers.join(", ")),
            Clone::clone,
        );
        let account = self
            .account
            .as_deref()
            .map(|label| format!(" [{}]", safe_line(label)))
            .unwrap_or_default();
        let description = match &self.details {
            BudgetAlertDetails::Cost(cost) => {
                let amount = if cost.coverage_complete {
                    format!("${:.2} estimated spend", cost.known_cost_usd)
                } else {
                    format!(
                        "at least ${:.2} known; coverage incomplete",
                        cost.known_cost_usd
                    )
                };
                format!(
                    "{} cost: {}; {amount}; ${:.2} limit; resets {}",
                    cost.period.name(),
                    self.health.name(),
                    cost.limit_usd,
                    cost.resets_at.to_rfc3339()
                )
            }
            BudgetAlertDetails::Quota(quota) => {
                let scope = quota.scope.as_deref().or(quota.window.as_deref());
                let label =
                    scope.map_or_else(String::new, |value| format!(" [{}]", safe_line(value)));
                let used = if quota.evidence == BudgetQuotaEvidence::Current {
                    quota.observed_used_percent.map_or_else(
                        || "usage unavailable".into(),
                        |value| format!("{value:.1}% used"),
                    )
                } else {
                    quota.evidence.description().into()
                };
                format!(
                    "{} quota{label}: {}; {used}; {:.1}% quota budget",
                    quota.period.name(),
                    self.health.name(),
                    quota.limit_percent
                )
            }
        };
        format!("[budget] {}{account} {description}", safe_line(&provider))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !valid_fingerprint(&self.event_id) {
            return Err(invalid("event identity"));
        }
        validate_scope(self.provider.as_deref(), &self.providers)?;
        if self.provider.is_none()
            && (self.account.is_some() || !matches!(self.details, BudgetAlertDetails::Cost(_)))
        {
            return Err(invalid("aggregate scope"));
        }
        validate_details(
            &self.details,
            match self.health {
                BudgetAlertHealth::Warning => BudgetHealth::Warning,
                BudgetAlertHealth::Exceeded => BudgetHealth::Exceeded,
                BudgetAlertHealth::Unknown => BudgetHealth::Unknown,
            },
        )
    }
}

fn safe_line(value: &str) -> String {
    value.chars().flat_map(char::escape_debug).collect()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuotaRecoveryScope {
    provider_period: String,
    account: Option<String>,
}

impl QuotaRecoveryScope {
    fn contains(&self, candidate: &Self) -> bool {
        self.provider_period == candidate.provider_period
            && self
                .account
                .as_ref()
                .is_none_or(|account| candidate.account.as_ref() == Some(account))
    }

    fn is_valid(&self) -> bool {
        valid_fingerprint(&self.provider_period)
            && self.account.as_deref().is_none_or(valid_fingerprint)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetSignal {
    context: String,
    level: Option<u8>,
    unknown: bool,
    period_reset: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing_quota: Option<QuotaRecoveryScope>,
}

impl BudgetSignal {
    fn observe(&mut self, reading: &Reading) -> bool {
        if self.context != reading.context {
            self.context.clone_from(&reading.context);
            self.level = None;
            self.unknown = false;
            self.period_reset = None;
        }
        let (reset, observed_at) = reading.quota_period();
        if let (Some(reset), Some(observed)) = (reset, observed_at) {
            // A corrected future reset estimate is not a new quota period.
            // Missing or stale evidence cannot erase a known period boundary.
            if self
                .period_reset
                .is_some_and(|previous| previous != reset && previous <= observed)
            {
                self.level = None;
                self.unknown = false;
            }
            self.period_reset = Some(reset);
        }
        match reading.health {
            BudgetHealth::Unknown => {
                let notify = !self.unknown;
                self.unknown = true;
                notify
            }
            BudgetHealth::Warning | BudgetHealth::Exceeded => {
                let level = if reading.health == BudgetHealth::Exceeded {
                    100
                } else {
                    reading.threshold().unwrap_or(0)
                };
                let notify = self.level.is_none_or(|previous| level > previous);
                // An incomplete cost lower bound can prove escalation, but a
                // smaller lower bound cannot establish recovery from a prior band.
                if notify || reading.proves_recovery() {
                    self.level = Some(level);
                }
                self.unknown = false;
                notify
            }
            BudgetHealth::Ok | BudgetHealth::Unconfigured => {
                self.level = None;
                self.unknown = false;
                false
            }
        }
    }
}

/// Only hashes, signal bands and the report clock are persisted as detector
/// state. Public observations are stored separately as immutable event records.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetAlertCheckpoint {
    version: u32,
    pub(crate) last_report_at: Option<DateTime<Utc>>,
    sequence: u64,
    states: BTreeMap<String, BudgetSignal>,
}

impl BudgetAlertCheckpoint {
    fn initial() -> Self {
        Self {
            version: 1,
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.version != 1
            || self.states.iter().any(|(key, state)| {
                !valid_fingerprint(key)
                    || !valid_fingerprint(&state.context)
                    || state.level.is_some_and(|level| !(1..=100).contains(&level))
                    || state
                        .missing_quota
                        .as_ref()
                        .is_some_and(|scope| !scope.is_valid() || state.level.is_some())
            })
        {
            return Err(invalid("checkpoint"));
        }
        Ok(())
    }

    fn rearm_missing_quotas(&mut self, readings: &[Reading]) {
        for state in self.states.values_mut().filter(|state| state.unknown) {
            let Some(scope) = &state.missing_quota else {
                continue;
            };
            let mut matching = readings.iter().filter(|reading| {
                reading
                    .quota_scope
                    .as_ref()
                    .is_some_and(|candidate| scope.contains(candidate))
            });
            let Some(first) = matching.next() else {
                continue;
            };
            // A missing window has no concrete window identity. Rearm only
            // after its account/period has fully recovered; absent accounts
            // and any remaining unknown evidence do not establish recovery.
            if first.has_current_quota() && matching.all(Reading::has_current_quota) {
                state.unknown = false;
            }
        }
    }

    fn evaluate(&mut self, namespace: &str, report: &BudgetReport) -> Result<Vec<BudgetAlert>> {
        self.validate()?;
        if self
            .last_report_at
            .is_some_and(|latest| report.generated_at <= latest)
        {
            return Ok(Vec::new());
        }
        let readings = readings(report)?;
        self.rearm_missing_quotas(&readings);
        let mut alerts = Vec::new();
        for reading in readings {
            let state = self
                .states
                .entry(reading.key.clone())
                .or_insert_with(|| BudgetSignal {
                    context: reading.context.clone(),
                    level: None,
                    unknown: false,
                    period_reset: None,
                    missing_quota: None,
                });
            if state.missing_quota.is_none() {
                state.missing_quota = reading.missing_quota_scope().cloned();
            }
            if !state.observe(&reading) {
                continue;
            }
            self.sequence = self
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid("event sequence"))?;
            let event_id =
                fingerprint(&(namespace, &reading.key, &reading.context, self.sequence))?;
            alerts.push(reading.into_alert(event_id)?);
        }
        self.last_report_at = Some(report.generated_at);
        Ok(alerts)
    }
}

struct Reading {
    key: String,
    context: String,
    provider: Option<String>,
    providers: Vec<String>,
    account: Option<String>,
    health: BudgetHealth,
    details: BudgetAlertDetails,
    quota_scope: Option<QuotaRecoveryScope>,
}

impl Reading {
    const fn proves_recovery(&self) -> bool {
        match &self.details {
            BudgetAlertDetails::Cost(cost) => cost.coverage_complete,
            BudgetAlertDetails::Quota(quota) => {
                matches!(quota.evidence, BudgetQuotaEvidence::Current)
            }
        }
    }

    const fn missing_quota_scope(&self) -> Option<&QuotaRecoveryScope> {
        if matches!(&self.details, BudgetAlertDetails::Quota(quota) if quota.window.is_none()) {
            self.quota_scope.as_ref()
        } else {
            None
        }
    }

    const fn has_current_quota(&self) -> bool {
        matches!(
            &self.details,
            BudgetAlertDetails::Quota(quota)
                if matches!(quota.evidence, BudgetQuotaEvidence::Current) && quota.window.is_some()
        )
    }

    const fn quota_period(&self) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        match &self.details {
            BudgetAlertDetails::Quota(quota)
                if matches!(quota.evidence, BudgetQuotaEvidence::Current) =>
            {
                (quota.resets_at, quota.observed_at)
            }
            _ => (None, None),
        }
    }

    const fn threshold(&self) -> Option<u8> {
        match &self.details {
            BudgetAlertDetails::Cost(cost) => cost.reached_threshold_percent,
            BudgetAlertDetails::Quota(quota) => quota.reached_threshold_percent,
        }
    }

    fn into_alert(self, event_id: String) -> Result<BudgetAlert> {
        let health = match self.health {
            BudgetHealth::Warning => BudgetAlertHealth::Warning,
            BudgetHealth::Exceeded => BudgetAlertHealth::Exceeded,
            BudgetHealth::Unknown => BudgetAlertHealth::Unknown,
            BudgetHealth::Ok | BudgetHealth::Unconfigured => {
                return Err(invalid("healthy notification"));
            }
        };
        let alert = BudgetAlert {
            event_id,
            provider: self.provider,
            providers: self.providers,
            account: self.account,
            health,
            details: self.details,
        };
        alert.validate()?;
        Ok(alert)
    }
}

/// A persistent detector shared by watch and daemon processes. Opening it is an
/// explicit opt-in to writing history; delivery is the caller's responsibility.
pub struct BudgetAlertMonitor {
    history: HistoryStore,
    namespace: String,
    origin: AlertOrigin,
}

impl BudgetAlertMonitor {
    /// Open history and identify the budget file by its canonical path.
    ///
    /// # Errors
    /// Returns an error if the configuration namespace or history is unavailable.
    pub fn open(history_path: &Path, budget_path: &Path, origin: AlertOrigin) -> Result<Self> {
        let namespace = configuration_key(budget_path)?;
        Ok(Self {
            history: HistoryStore::open(history_path)?,
            namespace,
            origin,
        })
    }

    /// Commit transitions and events atomically before returning notifications.
    /// The saved checkpoint is reread under a writer lock on every observation.
    /// Reports older than or equal to the last committed clock cannot rearm it.
    ///
    /// # Errors
    /// Returns an error for a mismatched report, invalid evidence, corrupt saved
    /// state or failed transaction. No uncommitted notifications are returned.
    pub fn observe(&self, report: &BudgetReport) -> Result<Vec<BudgetAlert>> {
        self.observe_if_current(report, || true)
    }

    /// Check a live monitor's generation after obtaining the SQLite writer
    /// lock. An observation retired while waiting must not consume a crossing.
    pub(crate) fn observe_if_current(
        &self,
        report: &BudgetReport,
        is_current: impl Fn() -> bool,
    ) -> Result<Vec<BudgetAlert>> {
        if configuration_key(Path::new(&report.config_path))? != self.namespace {
            return Err(invalid("configuration namespace"));
        }
        self.history
            .budget_history()
            .observe(&self.namespace, self.origin, |saved| {
                if !is_current() {
                    return Err(CautError::Config(
                        "Budget configuration changed before alert persistence".into(),
                    ));
                }
                let mut checkpoint = saved.unwrap_or_else(BudgetAlertCheckpoint::initial);
                let alerts = checkpoint.evaluate(&self.namespace, report)?;
                if !is_current() {
                    return Err(CautError::Config(
                        "Budget configuration changed during alert evaluation".into(),
                    ));
                }
                Ok((checkpoint, alerts))
            })
    }
}

fn configuration_key(path: &Path) -> Result<String> {
    let mut unresolved = Vec::new();
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let resolved = loop {
        match std::fs::canonicalize(&current) {
            Ok(mut base) => {
                for part in unresolved.iter().rev() {
                    base.push(part);
                }
                break base;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or_else(|| invalid("configuration path"))?;
                unresolved.push(PathBuf::from(name));
                if !current.pop() {
                    return Err(invalid("configuration path"));
                }
            }
            Err(error) => return Err(error.into()),
        }
    };
    let mut hash = Sha256::new();
    hash.update(b"caut-budget-alerts-v1\0");
    hash.update(resolved.as_os_str().as_encoded_bytes());
    Ok(hex::encode(hash.finalize()))
}

fn readings(report: &BudgetReport) -> Result<Vec<Reading>> {
    let mut readings = Vec::new();
    for provider in &report.providers {
        validate_scope(Some(&provider.provider), &[])?;
        for cost in &provider.budgets {
            readings.push(cost_reading(
                Some(&provider.provider),
                &[],
                cost,
                provider.log_files,
                provider.undated_responses,
                report.generated_at,
            )?);
        }
        for quota in &provider.quota_budgets {
            readings.push(quota_reading(
                &provider.provider,
                quota,
                report.generated_at,
            )?);
        }
    }
    if let Some(aggregate) = &report.aggregate {
        let mut providers = aggregate.providers.clone();
        providers.sort();
        providers.dedup();
        validate_scope(None, &providers)?;
        for cost in &aggregate.budgets {
            readings.push(cost_reading(
                None,
                &providers,
                cost,
                aggregate.log_files,
                aggregate.undated_responses,
                report.generated_at,
            )?);
        }
    }
    let mut keys = std::collections::BTreeSet::new();
    if readings.iter().any(|reading| !keys.insert(&reading.key)) {
        return Err(invalid("duplicate budget observation"));
    }
    Ok(readings)
}

fn cost_reading(
    provider: Option<&str>,
    providers: &[String],
    cost: &CostBudgetStatus,
    log_files: usize,
    undated_responses: usize,
    now: DateTime<Utc>,
) -> Result<Reading> {
    if now < cost.window.start_inclusive || now >= cost.window.resets_at {
        return Err(invalid("cost period"));
    }
    let key = fingerprint(&("cost", provider, cost.window.period.name()))?;
    let context = fingerprint(&(
        providers,
        cost.window.start_inclusive.with_timezone(&Utc),
        cost.window.resets_at.with_timezone(&Utc),
        cost.limit_usd.to_bits(),
        cost.limit_source,
    ))?;
    let details = BudgetAlertDetails::Cost(CostBudgetAlert {
        period: cost.window.period.into(),
        start_inclusive: cost.window.start_inclusive,
        resets_at: cost.window.resets_at,
        limit_usd: cost.limit_usd,
        known_cost_usd: cost.known_cost_usd,
        spent_usd: cost.spent_usd,
        remaining_usd: cost.remaining_usd,
        percent_used: cost.percent_used,
        known_percent_used: cost.known_percent_used,
        coverage_complete: cost.coverage_complete,
        priced_responses: cost.priced_responses,
        unpriced_responses: cost.unpriced_responses,
        undated_responses,
        log_files,
        reached_threshold_percent: cost.reached_threshold_percent,
    });
    validate_details(&details, cost.health)?;
    Ok(Reading {
        key,
        context,
        provider: provider.map(str::to_owned),
        providers: providers.to_vec(),
        account: None,
        health: cost.health,
        details,
        quota_scope: None,
    })
}

fn quota_reading(provider: &str, quota: &QuotaBudgetStatus, now: DateTime<Utc>) -> Result<Reading> {
    if quota.evidence == QuotaEvidence::Current
        && (quota.observed_at.is_none_or(|observed| {
            observed > now
                || (now - observed)
                    .to_std()
                    .is_ok_and(|age| age.as_secs() > DEFAULT_OFFLINE_TTL_SECS)
        }) || quota.resets_at.is_some_and(|reset| reset <= now))
    {
        return Err(invalid("current quota clock"));
    }
    let fallback_label = quota.account_id.is_none().then_some(&quota.account_label);
    let key = fingerprint(&(
        "quota",
        provider,
        &quota.account_id,
        fallback_label,
        &quota.source,
        quota.period.name(),
        quota.window_minutes,
        quota.window,
        &quota.scope,
        &quota.kind,
    ))?;
    let context = fingerprint(&(quota.limit_percent.to_bits(), quota.limit_source))?;
    let details = BudgetAlertDetails::Quota(QuotaBudgetAlert {
        period: quota.period.into(),
        limit_percent: quota.limit_percent,
        observed_used_percent: quota.observed_used_percent,
        observed_at: quota.observed_at,
        resets_at: quota.resets_at,
        window_minutes: quota.window_minutes,
        window: quota.window.map(str::to_owned),
        scope: quota.scope.clone(),
        evidence: quota.evidence.into(),
        reached_threshold_percent: quota.reached_threshold_percent,
    });
    validate_details(&details, quota.health)?;
    let account_scope = (quota.account_id.is_some() || quota.account_label.is_some())
        .then(|| fingerprint(&(&quota.account_id, fallback_label)))
        .transpose()?;
    Ok(Reading {
        key,
        context,
        provider: Some(provider.to_owned()),
        providers: Vec::new(),
        account: quota.account_label.clone(),
        health: quota.health,
        details,
        quota_scope: Some(QuotaRecoveryScope {
            provider_period: fingerprint(&(provider, quota.period.name(), quota.window_minutes))?,
            account: account_scope,
        }),
    })
}

fn validate_scope(provider: Option<&str>, providers: &[String]) -> Result<()> {
    let valid_provider =
        |name: &str| Provider::from_cli_name(name).is_ok_and(|value| value.cli_name() == name);
    if provider.map_or_else(
        || {
            providers.is_empty()
                || providers.iter().any(|name| !valid_provider(name))
                || providers.windows(2).any(|pair| pair[0] >= pair[1])
        },
        |name| !valid_provider(name) || !providers.is_empty(),
    ) {
        return Err(invalid("provider scope"));
    }
    Ok(())
}

fn validate_details(details: &BudgetAlertDetails, health: BudgetHealth) -> Result<()> {
    let threshold = match details {
        BudgetAlertDetails::Cost(cost) => {
            validate_cost(cost, health)?;
            cost.reached_threshold_percent
        }
        BudgetAlertDetails::Quota(quota) => {
            validate_quota(quota, health)?;
            quota.reached_threshold_percent
        }
    };
    if threshold.is_some_and(|value| !(1..=100).contains(&value))
        || (health == BudgetHealth::Warning && threshold.is_none())
        || (matches!(health, BudgetHealth::Ok | BudgetHealth::Unknown) && threshold.is_some())
        || health == BudgetHealth::Unconfigured
    {
        return Err(invalid("threshold evidence"));
    }
    Ok(())
}

fn validate_cost(cost: &CostBudgetAlert, health: BudgetHealth) -> Result<()> {
    if cost.start_inclusive >= cost.resets_at
        || !nonnegative(cost.limit_usd)
        || !nonnegative(cost.known_cost_usd)
        || [
            cost.spent_usd,
            cost.remaining_usd,
            cost.percent_used,
            cost.known_percent_used,
        ]
        .into_iter()
        .flatten()
        .any(|value| !nonnegative(value))
    {
        return Err(invalid("cost evidence"));
    }
    if cost.coverage_complete {
        if cost
            .spent_usd
            .is_none_or(|spent| spent.to_bits() != cost.known_cost_usd.to_bits())
            || cost.remaining_usd.is_none()
            || cost.unpriced_responses != 0
            || cost.undated_responses != 0
            || cost.log_files == 0
            || health == BudgetHealth::Unknown
        {
            return Err(invalid("complete cost coverage"));
        }
    } else if cost.spent_usd.is_some()
        || cost.remaining_usd.is_some()
        || cost.percent_used.is_some()
        || health == BudgetHealth::Ok
    {
        return Err(invalid("incomplete cost coverage"));
    }
    let exceeded = (cost.limit_usd > 0.0 && cost.known_cost_usd >= cost.limit_usd)
        || (cost.limit_usd == 0.0 && cost.known_cost_usd > 0.0);
    if exceeded != (health == BudgetHealth::Exceeded) {
        return Err(invalid("cost limit evidence"));
    }
    if cost.reached_threshold_percent.is_some_and(|threshold| {
        cost.limit_usd <= 0.0
            || cost.known_cost_usd < cost.limit_usd * (f64::from(threshold) / 100.0)
    }) || (health == BudgetHealth::Ok && cost.reached_threshold_percent.is_some())
    {
        return Err(invalid("cost threshold evidence"));
    }
    Ok(())
}

fn validate_quota(quota: &QuotaBudgetAlert, health: BudgetHealth) -> Result<()> {
    if !quota.limit_percent.is_finite()
        || !(0.0..=100.0).contains(&quota.limit_percent)
        || !matches!(
            (quota.period, quota.window_minutes),
            (BudgetAlertPeriod::Daily, 1_440) | (BudgetAlertPeriod::Weekly, 10_080)
        )
        || quota.window.as_deref().is_some_and(|window| {
            !matches!(window, "primary" | "secondary" | "tertiary" | "scoped")
        })
        || quota
            .observed_used_percent
            .is_some_and(|used| !used.is_finite())
    {
        return Err(invalid("quota evidence"));
    }
    if quota.evidence == BudgetQuotaEvidence::Current {
        let Some(used) = quota.observed_used_percent else {
            return Err(invalid("current quota evidence"));
        };
        if !(0.0..=100.0).contains(&used)
            || quota.observed_at.is_none()
            || quota.window.is_none()
            || health == BudgetHealth::Unknown
            || ((used > 0.0 && used >= quota.limit_percent) != (health == BudgetHealth::Exceeded))
        {
            return Err(invalid("current quota evidence"));
        }
        if quota.reached_threshold_percent.is_some_and(|threshold| {
            quota.limit_percent <= 0.0
                || used < quota.limit_percent * (f64::from(threshold) / 100.0)
        }) || (health == BudgetHealth::Ok && quota.reached_threshold_percent.is_some())
        {
            return Err(invalid("quota threshold evidence"));
        }
    } else if health != BudgetHealth::Unknown {
        return Err(invalid("unknown quota evidence"));
    }
    Ok(())
}

fn nonnegative(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

pub(crate) fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

pub(crate) fn invalid(part: &str) -> CautError {
    CautError::Config(format!("Invalid budget alert {part}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use rusqlite::Connection;

    use crate::core::budget_status::{
        AggregateBudgetStatus, BudgetPeriod, BudgetSettings, BudgetTimezone, ProviderBudgetStatus,
    };
    use crate::core::budgets::BudgetPriority;
    use crate::storage::budget_alerts::{BudgetAlertFilter, BudgetHistory};

    struct Fixture {
        _directory: tempfile::TempDir,
        database: PathBuf,
        config: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("history.sqlite");
            let config = directory.path().join("budgets.toml");
            std::fs::write(&config, "[claude]\ndaily_cost_usd = 100.0\n").unwrap();
            Self {
                _directory: directory,
                database,
                config,
            }
        }

        fn monitor(&self, origin: AlertOrigin) -> BudgetAlertMonitor {
            BudgetAlertMonitor::open(&self.database, &self.config, origin).unwrap()
        }

        fn connection(&self) -> Connection {
            Connection::open(&self.database).unwrap()
        }

        fn event_count(&self) -> i64 {
            self.connection()
                .query_row("SELECT COUNT(*) FROM budget_alert_events", [], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }

    fn clock(seconds: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T12:00:00.123456789Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(seconds)
    }

    fn cost_report(
        path: &Path,
        now: DateTime<Utc>,
        known: f64,
        health: BudgetHealth,
        threshold: Option<u8>,
    ) -> BudgetReport {
        let start = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .fixed_offset();
        let cost = CostBudgetStatus {
            window: BudgetPeriod {
                period: CostPeriod::Daily,
                start_inclusive: start,
                resets_at: start + Duration::days(1),
            },
            limit_usd: 100.0,
            limit_source: BudgetPriority::ProviderSpecific,
            known_cost_usd: known,
            spent_usd: Some(known),
            remaining_usd: Some((100.0 - known).max(0.0)),
            percent_used: Some(known),
            known_percent_used: Some(known),
            health,
            coverage_complete: true,
            priced_responses: 1,
            unpriced_responses: 0,
            unpriced_models: Vec::new(),
            reached_threshold_percent: threshold,
            next_alert_percent: None,
            next_alert_cost_usd: None,
            remaining_to_next_alert_usd: None,
            forecast: None,
        };
        BudgetReport {
            schema_version: "caut.v1",
            command: "budget",
            generated_at: now,
            config_path: path.display().to_string(),
            configuration_present: true,
            settings: BudgetSettings {
                timezone: BudgetTimezone::Utc,
                ..BudgetSettings::default()
            },
            health,
            providers: vec![ProviderBudgetStatus {
                provider: "claude".into(),
                health,
                source: "localResponseLogs",
                observed_through_exclusive: now,
                log_files: 1,
                undated_responses: 0,
                budgets: vec![cost],
                quota_budgets: Vec::new(),
                unsupported_limits: Vec::new(),
                issues: Vec::new(),
            }],
            aggregate: None,
            note: "",
        }
    }

    fn incomplete(report: &mut BudgetReport) {
        let cost = &mut report.providers[0].budgets[0];
        cost.coverage_complete = false;
        cost.spent_usd = None;
        cost.remaining_usd = None;
        cost.percent_used = None;
        cost.unpriced_responses = 1;
        cost.unpriced_models = vec!["private-unpriced-model".into()];
        report.providers[0].issues = vec!["secret-token in /private/session/log".into()];
    }

    fn quota_report(path: &Path, now: DateTime<Utc>) -> BudgetReport {
        let mut report = cost_report(path, now, 0.0, BudgetHealth::Warning, None);
        let provider = &mut report.providers[0];
        provider.source = "usageHistory";
        provider.budgets.clear();
        provider.quota_budgets = vec![QuotaBudgetStatus {
            period: CostPeriod::Daily,
            limit_percent: 80.0,
            limit_source: BudgetPriority::ProviderSpecific,
            account_id: Some("private-account-id".into()),
            account_label: Some("work".into()),
            source: Some("private-source-token".into()),
            observed_at: Some(now),
            window_minutes: 1_440,
            window: Some("scoped"),
            scope: Some("Opus".into()),
            kind: Some("daily_scoped".into()),
            resets_at: Some(clock(7_200)),
            observed_used_percent: Some(60.0),
            reached_threshold_percent: Some(75),
            evidence: QuotaEvidence::Current,
            health: BudgetHealth::Warning,
        }];
        report
    }

    fn missing_quota_report(path: &Path, now: DateTime<Utc>) -> BudgetReport {
        let mut report = quota_report(path, now);
        report.health = BudgetHealth::Unknown;
        let provider = &mut report.providers[0];
        provider.health = BudgetHealth::Unknown;
        let quota = &mut provider.quota_budgets[0];
        quota.window = None;
        quota.scope = None;
        quota.kind = None;
        quota.resets_at = None;
        quota.observed_used_percent = None;
        quota.reached_threshold_percent = None;
        quota.evidence = QuotaEvidence::MissingWindow;
        quota.health = BudgetHealth::Unknown;
        report
    }

    #[test]
    fn missing_quota_rearms_only_after_its_account_and_period_recover() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut current = quota_report(&fixture.config, clock(0));
        assert_eq!(monitor.observe(&current).unwrap().len(), 1);
        let mut missing = missing_quota_report(&fixture.config, clock(1));
        assert_eq!(monitor.observe(&missing).unwrap().len(), 1);

        let mut other_account = quota_report(&fixture.config, clock(2));
        let mut other_provider = other_account.clone();
        let mut other_period = other_account.clone();
        other_account.providers[0].quota_budgets[0].account_id = Some("other-account".into());
        other_provider.providers[0].provider = "codex".into();
        let weekly = &mut other_period.providers[0].quota_budgets[0];
        weekly.period = CostPeriod::Weekly;
        weekly.window_minutes = 10_080;
        for (index, mut other) in [other_account, other_provider, other_period]
            .into_iter()
            .enumerate()
        {
            other.generated_at = clock(2 + i64::try_from(index).unwrap());
            assert_eq!(monitor.observe(&other).unwrap().len(), 1);
        }
        missing.generated_at = clock(5);
        assert_eq!(monitor.observe(&missing).unwrap().len(), 0);

        current.generated_at = clock(6);
        assert_eq!(monitor.observe(&current).unwrap().len(), 0);
        missing.generated_at = clock(7);
        assert_eq!(monitor.observe(&missing).unwrap().len(), 1);
        let mut stale = current.clone();
        stale.generated_at = clock(8);
        let quota = &mut stale.providers[0].quota_budgets[0];
        quota.evidence = QuotaEvidence::Stale;
        quota.health = BudgetHealth::Unknown;
        quota.reached_threshold_percent = None;
        assert_eq!(monitor.observe(&stale).unwrap().len(), 1);
        missing.generated_at = clock(9);
        assert_eq!(monitor.observe(&missing).unwrap().len(), 0);

        current.generated_at = clock(10);
        assert_eq!(monitor.observe(&current).unwrap().len(), 0);
        missing.generated_at = clock(11);
        assert_eq!(monitor.observe(&missing).unwrap().len(), 1);
        current.generated_at = clock(12);
        assert_eq!(monitor.observe(&current).unwrap().len(), 0);
    }

    #[test]
    fn missing_provider_history_requires_complete_recovery_across_accounts() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut missing = missing_quota_report(&fixture.config, clock(0));
        let quota = &mut missing.providers[0].quota_budgets[0];
        quota.account_id = None;
        quota.account_label = None;
        quota.source = None;
        quota.observed_at = None;
        quota.evidence = QuotaEvidence::MissingObservation;
        assert_eq!(monitor.observe(&missing).unwrap().len(), 1);

        let mut partial = quota_report(&fixture.config, clock(1));
        let mut other =
            missing_quota_report(&fixture.config, clock(1)).providers[0].quota_budgets[0].clone();
        other.account_id = Some("other-account".into());
        other.account_label = Some("other".into());
        partial.providers[0].quota_budgets.push(other);
        assert_eq!(monitor.observe(&partial).unwrap().len(), 2);
        missing.generated_at = clock(2);
        assert_eq!(monitor.observe(&missing).unwrap().len(), 0);

        let mut recovered = quota_report(&fixture.config, clock(3));
        let mut other = recovered.providers[0].quota_budgets[0].clone();
        other.account_id = Some("other-account".into());
        other.account_label = Some("other".into());
        recovered.providers[0].quota_budgets.push(other);
        assert_eq!(monitor.observe(&recovered).unwrap().len(), 1);
        let restarted = fixture.monitor(AlertOrigin::Daemon);
        missing.generated_at = clock(4);
        assert_eq!(restarted.observe(&missing).unwrap().len(), 1);
        recovered.generated_at = clock(5);
        assert_eq!(restarted.observe(&recovered).unwrap().len(), 0);
    }

    #[test]
    fn cost_bands_escalate_without_spamming_and_recoveries_rearm() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let first = monitor
            .observe(&cost_report(
                &fixture.config,
                clock(0),
                75.0,
                BudgetHealth::Warning,
                Some(75),
            ))
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event_name(), "budget.threshold");
        assert!(!first[0].is_critical());
        for (second, amount) in [(1, 76.0), (2, 89.0)] {
            assert_eq!(
                monitor
                    .observe(&cost_report(
                        &fixture.config,
                        clock(second),
                        amount,
                        BudgetHealth::Warning,
                        Some(75)
                    ))
                    .unwrap()
                    .len(),
                0
            );
        }
        let higher = monitor
            .observe(&cost_report(
                &fixture.config,
                clock(3),
                90.0,
                BudgetHealth::Warning,
                Some(90),
            ))
            .unwrap();
        assert_eq!(higher.len(), 1);
        let exceeded = monitor
            .observe(&cost_report(
                &fixture.config,
                clock(4),
                100.0,
                BudgetHealth::Exceeded,
                Some(90),
            ))
            .unwrap();
        assert_eq!(exceeded.len(), 1);
        assert!(exceeded[0].is_critical());
        assert_eq!(
            monitor
                .observe(&cost_report(
                    &fixture.config,
                    clock(5),
                    150.0,
                    BudgetHealth::Exceeded,
                    Some(90)
                ))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            monitor
                .observe(&cost_report(
                    &fixture.config,
                    clock(6),
                    10.0,
                    BudgetHealth::Ok,
                    None
                ))
                .unwrap()
                .len(),
            0
        );
        let recovered = monitor
            .observe(&cost_report(
                &fixture.config,
                clock(7),
                75.0,
                BudgetHealth::Warning,
                Some(75),
            ))
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_ne!(first[0].event_id, recovered[0].event_id);
        assert_eq!(fixture.event_count(), 4);
    }

    #[test]
    fn unknown_costs_keep_lower_bounds_and_do_not_rearm_thresholds() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Daemon);
        let warning = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        assert_eq!(monitor.observe(&warning).unwrap().len(), 1);
        let mut unknown = cost_report(&fixture.config, clock(1), 10.0, BudgetHealth::Unknown, None);
        incomplete(&mut unknown);
        let alerts = monitor.observe(&unknown).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event_name(), "budget.unknown");
        assert!(alerts[0].message().contains("coverage incomplete"));
        let json = serde_json::to_value(&alerts[0]).unwrap();
        assert_eq!(json["details"]["knownCostUsd"], 10.0);
        assert!(json["details"]["spentUsd"].is_null());
        assert!(!json.to_string().contains("private"));
        assert!(!json.to_string().contains("secret-token"));
        unknown.generated_at = clock(2);
        assert_eq!(monitor.observe(&unknown).unwrap().len(), 0);
        let mut resumed = warning;
        resumed.generated_at = clock(3);
        assert_eq!(monitor.observe(&resumed).unwrap().len(), 0);
        let mut lower_bound = cost_report(
            &fixture.config,
            clock(4),
            110.0,
            BudgetHealth::Exceeded,
            Some(90),
        );
        incomplete(&mut lower_bound);
        let alerts = monitor.observe(&lower_bound).unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].is_critical());
        assert!(alerts[0].message().contains("at least $110.00"));
    }

    #[test]
    fn incomplete_cost_warnings_preserve_prior_bands_until_verified_recovery() {
        for initial_complete in [false, true] {
            let fixture = Fixture::new();
            let monitor = fixture.monitor(AlertOrigin::Watch);
            let observations = [
                (75.0, BudgetHealth::Warning, Some(75), false, 1),
                (90.0, BudgetHealth::Warning, Some(90), false, 1),
                (110.0, BudgetHealth::Exceeded, Some(90), initial_complete, 1),
                (75.0, BudgetHealth::Warning, Some(75), false, 0),
                (90.0, BudgetHealth::Warning, Some(90), false, 0),
                (110.0, BudgetHealth::Exceeded, Some(90), false, 0),
                (75.0, BudgetHealth::Warning, Some(75), true, 0),
                (90.0, BudgetHealth::Warning, Some(90), false, 1),
                (110.0, BudgetHealth::Exceeded, Some(90), true, 1),
                (10.0, BudgetHealth::Ok, None, true, 0),
                (75.0, BudgetHealth::Warning, Some(75), false, 1),
            ];
            for (index, (known, health, threshold, complete, expected)) in
                observations.into_iter().enumerate()
            {
                let mut report = cost_report(
                    &fixture.config,
                    clock(i64::try_from(index).unwrap()),
                    known,
                    health,
                    threshold,
                );
                if !complete {
                    incomplete(&mut report);
                }
                assert_eq!(
                    monitor.observe(&report).unwrap().len(),
                    expected,
                    "observation {index}, initial complete coverage {initial_complete}"
                );
            }
            assert_eq!(fixture.event_count(), 6);
        }
    }

    #[test]
    fn new_periods_and_changed_limits_start_new_signals() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let first = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        assert_eq!(monitor.observe(&first).unwrap().len(), 1);
        let next_day = cost_report(
            &fixture.config,
            clock(86_400),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        assert_eq!(monitor.observe(&next_day).unwrap().len(), 1);
        let mut changed = next_day;
        changed.generated_at = clock(86_401);
        let cost = &mut changed.providers[0].budgets[0];
        cost.limit_usd = 90.0;
        cost.remaining_usd = Some(15.0);
        cost.percent_used = Some(75.0 / 90.0 * 100.0);
        cost.known_percent_used = cost.percent_used;
        assert_eq!(monitor.observe(&changed).unwrap().len(), 1);
        assert_eq!(fixture.event_count(), 3);
    }

    #[test]
    fn zero_cost_limit_alerts_only_when_known_spending_is_positive() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut empty = cost_report(&fixture.config, clock(0), 0.0, BudgetHealth::Ok, None);
        let cost = &mut empty.providers[0].budgets[0];
        cost.limit_usd = 0.0;
        cost.remaining_usd = Some(0.0);
        cost.percent_used = None;
        cost.known_percent_used = None;
        assert_eq!(monitor.observe(&empty).unwrap().len(), 0);
        empty.generated_at = clock(1);
        let cost = &mut empty.providers[0].budgets[0];
        cost.known_cost_usd = 0.01;
        cost.spent_usd = Some(0.01);
        cost.health = BudgetHealth::Exceeded;
        let alerts = monitor.observe(&empty).unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].is_critical());
    }

    #[test]
    fn quota_account_source_and_scope_identity_is_private_and_independent() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Daemon);
        let mut report = quota_report(&fixture.config, clock(0));
        let first = monitor.observe(&report).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].account.as_deref(), Some("work"));
        let json = serde_json::to_value(&first[0]).unwrap();
        assert_eq!(json["details"]["kind"], "quota");
        assert_eq!(json["details"]["limitPercent"], 80.0);
        assert_eq!(json["details"]["observedUsedPercent"], 60.0);
        assert!(!json.to_string().contains("private"));
        report.generated_at = clock(1);
        report.providers[0].quota_budgets[0].account_id = Some("another-private-account".into());
        assert_eq!(monitor.observe(&report).unwrap().len(), 1);
        report.generated_at = clock(2);
        report.providers[0].quota_budgets[0].source = Some("api".into());
        assert_eq!(monitor.observe(&report).unwrap().len(), 1);
        report.generated_at = clock(3);
        report.providers[0].quota_budgets[0].scope = Some("Sonnet".into());
        assert_eq!(monitor.observe(&report).unwrap().len(), 1);
        let saved: String = fixture
            .connection()
            .query_row(
                "SELECT state_json FROM budget_alert_checkpoints",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!saved.contains("private"));
        assert!(!saved.contains("work"));
        assert!(!saved.contains("Sonnet"));
    }

    #[test]
    fn quota_reset_corrections_do_not_spam_but_observed_new_periods_rearm() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut report = quota_report(&fixture.config, clock(0));
        assert_eq!(monitor.observe(&report).unwrap().len(), 1);
        report.generated_at = clock(1);
        report.providers[0].quota_budgets[0].resets_at = Some(clock(7_260));
        assert_eq!(monitor.observe(&report).unwrap().len(), 0);
        report.generated_at = clock(2);
        report.providers[0].quota_budgets[0].resets_at = None;
        assert_eq!(monitor.observe(&report).unwrap().len(), 0);
        report.generated_at = clock(7_261);
        let quota = &mut report.providers[0].quota_budgets[0];
        quota.observed_at = Some(report.generated_at);
        quota.resets_at = Some(clock(14_400));
        assert_eq!(monitor.observe(&report).unwrap().len(), 1);
    }

    #[test]
    fn stale_quota_warns_unknown_without_claiming_current_exhaustion() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut report = quota_report(&fixture.config, clock(0));
        let quota = &mut report.providers[0].quota_budgets[0];
        quota.evidence = QuotaEvidence::Stale;
        quota.health = BudgetHealth::Unknown;
        quota.reached_threshold_percent = None;
        quota.observed_used_percent = Some(100.0);
        let alerts = monitor.observe(&report).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].health, BudgetAlertHealth::Unknown);
        assert!(!alerts[0].is_critical());
        assert!(alerts[0].message().contains("observation is stale"));
        assert!(!alerts[0].message().contains("100.0% used"));
        report.generated_at = clock(1);
        assert_eq!(monitor.observe(&report).unwrap().len(), 0);
    }

    #[test]
    fn old_and_equal_report_clocks_cannot_undo_a_newer_warning() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let first = cost_report(
            &fixture.config,
            clock(10),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        assert_eq!(monitor.observe(&first).unwrap().len(), 1);
        for second in [9, 10] {
            assert_eq!(
                monitor
                    .observe(&cost_report(
                        &fixture.config,
                        clock(second),
                        0.0,
                        BudgetHealth::Ok,
                        None
                    ))
                    .unwrap()
                    .len(),
                0
            );
        }
        assert_eq!(
            monitor
                .observe(&cost_report(
                    &fixture.config,
                    clock(11),
                    80.0,
                    BudgetHealth::Warning,
                    Some(75)
                ))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(fixture.event_count(), 1);
    }

    #[test]
    fn restarts_existing_monitors_and_canonical_config_aliases_share_state() {
        let fixture = Fixture::new();
        let first = fixture.monitor(AlertOrigin::Watch);
        let second = fixture.monitor(AlertOrigin::Daemon);
        let report = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        let alerts = first.observe(&report).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(second.observe(&report).unwrap().len(), 0);
        drop(first);
        let alias = fixture
            .config
            .parent()
            .unwrap()
            .join(".")
            .join("budgets.toml");
        let restarted =
            BudgetAlertMonitor::open(&fixture.database, &alias, AlertOrigin::Watch).unwrap();
        std::fs::write(
            &fixture.config,
            "# same policy, rewritten file\n[claude]\ndaily_cost_usd=100.0\n",
        )
        .unwrap();
        let later = cost_report(&alias, clock(1), 76.0, BudgetHealth::Warning, Some(75));
        assert_eq!(restarted.observe(&later).unwrap().len(), 0);
        let records = BudgetHistory::new(&fixture.connection())
            .list(&BudgetAlertFilter::default())
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].alert.event_id, alerts[0].event_id);
        assert_eq!(records[0].origin, AlertOrigin::Watch);
    }

    #[test]
    fn retired_observation_waiting_for_writer_does_not_consume_the_crossing() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let connection = fixture.connection();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let report = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        let current = Arc::new(AtomicU64::new(1));
        let generation = Arc::clone(&current);
        let (started, begun) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result =
                monitor.observe_if_current(&report, || generation.load(Ordering::SeqCst) == 1);
            (monitor, result)
        });
        begun
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        // The writer lock prevents this observation from committing while it
        // is current, independently of native-thread scheduling. A same-policy
        // rewrite retires it before that lock is released.
        std::fs::write(
            &fixture.config,
            "# rewritten during persistence\n[claude]\ndaily_cost_usd = 100.0\n",
        )
        .unwrap();
        current.store(2, Ordering::SeqCst);
        connection.execute_batch("ROLLBACK").unwrap();
        let (monitor, result) = worker.join().unwrap();
        assert!(result.is_err());
        assert_eq!(fixture.event_count(), 0);
        let checkpoints: i64 = connection
            .query_row("SELECT COUNT(*) FROM budget_alert_checkpoints", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            checkpoints, 0,
            "a retired observation cannot suppress future delivery"
        );

        let current_report = cost_report(
            &fixture.config,
            clock(1),
            76.0,
            BudgetHealth::Warning,
            Some(75),
        );
        assert_eq!(monitor.observe(&current_report).unwrap().len(), 1);
        assert_eq!(fixture.event_count(), 1);
        assert!(monitor.observe(&current_report).unwrap().is_empty());
    }

    #[test]
    fn concurrent_observers_commit_only_one_detection() {
        let fixture = Fixture::new();
        let monitors = [
            fixture.monitor(AlertOrigin::Watch),
            fixture.monitor(AlertOrigin::Daemon),
        ];
        let report = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = monitors
            .into_iter()
            .map(|monitor| {
                let barrier = std::sync::Arc::clone(&barrier);
                let report = report.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    monitor.observe(&report).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let count: usize = workers
            .into_iter()
            .map(|worker| worker.join().unwrap().len())
            .sum();
        assert_eq!(count, 1);
        assert_eq!(fixture.event_count(), 1);
    }

    #[test]
    fn failed_event_insert_rolls_back_every_event_and_the_checkpoint() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let conn = fixture.connection();
        conn.execute_batch(
            "CREATE TRIGGER reject_second_budget BEFORE INSERT ON budget_alert_events
            WHEN NEW.provider = 'codex' BEGIN SELECT RAISE(ABORT, 'reject second event'); END;",
        )
        .unwrap();
        let mut report = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        let mut codex = report.providers[0].clone();
        codex.provider = "codex".into();
        report.providers.push(codex);
        assert!(monitor.observe(&report).is_err());
        assert_eq!(fixture.event_count(), 0);
        let checkpoints: i64 = conn
            .query_row("SELECT COUNT(*) FROM budget_alert_checkpoints", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(checkpoints, 0);
        conn.execute_batch("DROP TRIGGER reject_second_budget")
            .unwrap();
        assert_eq!(monitor.observe(&report).unwrap().len(), 2);
        assert_eq!(fixture.event_count(), 2);
    }

    #[test]
    fn corrupt_checkpoints_fail_closed_without_exposing_rejected_documents() {
        for malformed in [
            "private-secret invalid JSON",
            r#"{"version":99,"last_report_at":null,"sequence":0,"states":{}}"#,
        ] {
            let fixture = Fixture::new();
            let monitor = fixture.monitor(AlertOrigin::Watch);
            let report = cost_report(
                &fixture.config,
                clock(0),
                75.0,
                BudgetHealth::Warning,
                Some(75),
            );
            assert_eq!(monitor.observe(&report).unwrap().len(), 1);
            let conn = fixture.connection();
            conn.execute(
                "UPDATE budget_alert_checkpoints SET state_json = ?1",
                [malformed],
            )
            .unwrap();
            let error = monitor
                .observe(&cost_report(
                    &fixture.config,
                    clock(1),
                    100.0,
                    BudgetHealth::Exceeded,
                    Some(90),
                ))
                .unwrap_err();
            assert!(!error.to_string().contains("private-secret"));
            assert_eq!(fixture.event_count(), 1);
            let saved: String = conn
                .query_row(
                    "SELECT state_json FROM budget_alert_checkpoints",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(saved, malformed);
        }
    }

    #[test]
    fn invalid_evidence_and_wrong_configurations_cannot_change_history() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Watch);
        let mut bad = cost_report(&fixture.config, clock(0), 10.0, BudgetHealth::Ok, None);
        incomplete(&mut bad);
        assert!(monitor.observe(&bad).is_err());
        let mut bad = quota_report(&fixture.config, clock(0));
        bad.providers[0].quota_budgets[0].observed_at = Some(clock(1));
        assert!(monitor.observe(&bad).is_err());
        let mut bad = cost_report(
            &fixture.config,
            clock(0),
            f64::NAN,
            BudgetHealth::Warning,
            Some(75),
        );
        assert!(monitor.observe(&bad).is_err());
        bad.config_path = fixture
            .config
            .with_file_name("different.toml")
            .display()
            .to_string();
        assert!(monitor.observe(&bad).is_err());
        assert_eq!(fixture.event_count(), 0);
    }

    #[test]
    fn aggregate_cohorts_and_nanosecond_history_filters_are_exact() {
        let fixture = Fixture::new();
        let monitor = fixture.monitor(AlertOrigin::Daemon);
        let mut report = cost_report(
            &fixture.config,
            clock(0),
            75.0,
            BudgetHealth::Warning,
            Some(75),
        );
        report.aggregate = Some(AggregateBudgetStatus {
            providers: vec!["codex".into(), "claude".into()],
            health: BudgetHealth::Warning,
            source: "localResponseLogs",
            observed_through_exclusive: report.generated_at,
            log_files: 2,
            undated_responses: 0,
            budgets: report.providers[0].budgets.clone(),
            issues: Vec::new(),
        });
        assert_eq!(monitor.observe(&report).unwrap().len(), 2);
        let conn = fixture.connection();
        let history = BudgetHistory::new(&conn);
        let filter = BudgetAlertFilter {
            provider: Some(Provider::Codex),
            since: Some(clock(0)),
            until: Some(clock(0)),
            ..BudgetAlertFilter::default()
        };
        let records = history.list(&filter).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].detected_at, clock(0));
        assert_eq!(records[0].alert.provider, None);
        assert_eq!(records[0].alert.providers, vec!["claude", "codex"]);
        let after = BudgetAlertFilter {
            since: Some(clock(0) + Duration::nanoseconds(1)),
            until: None,
            ..filter.clone()
        };
        assert_eq!(history.list(&after).unwrap().len(), 0);
        let account = BudgetAlertFilter {
            account: Some("work".into()),
            ..filter
        };
        assert_eq!(history.list(&account).unwrap().len(), 0);
        assert_eq!(
            history
                .list(&BudgetAlertFilter {
                    limit: 1,
                    ..BudgetAlertFilter::default()
                })
                .unwrap()
                .len(),
            1
        );
        report.generated_at = clock(1);
        report.aggregate.as_mut().unwrap().providers = vec!["claude".into(), "gemini".into()];
        let changed = monitor.observe(&report).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].providers, vec!["claude", "gemini"]);
    }
}
