//! Notification delivery scheduling. Detection, cooldowns and durable history
//! are independent of this bounded, memory-only queue. Deferred events retain
//! their original contents and detection time; fresh observations must still
//! confirm their condition before external delivery can resume.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Local, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AlertCondition, QuotaAlert, QuotaAlertConfig, Reading, fresh, measured_eta};
use crate::core::budget_alerts::{
    BudgetAlert, BudgetAlertDetails, BudgetAlertHealth, BudgetQuotaEvidence,
};
use crate::core::budget_status::{BudgetHealth, BudgetReport, CostBudgetStatus, QuotaBudgetStatus};
use crate::core::models::ProviderPayload;
use crate::error::{CautError, Result};

const MAX_DEFERRED: usize = 256;
const MAX_EVENT_BYTES: usize = 16 * 1024;

/// Daily quiet hours for desktop and webhook delivery only. Critical quota
/// warnings, urgent forecasts and exceeded budgets bypass this schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuietHoursConfig {
    pub enabled: bool,
    pub start: String,
    pub end: String,
    pub timezone: String,
}

impl Default for QuietHoursConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start: "22:00".into(),
            end: "08:00".into(),
            timezone: "local".into(),
        }
    }
}

impl QuietHoursConfig {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Validate disabled entries too, so enabling an existing schedule cannot
    /// silently change the interpretation of its times or timezone.
    ///
    /// # Errors
    /// Returns an error for invalid wall-clock times, an empty interval or an
    /// unrecognized timezone.
    pub fn validate(&self) -> Result<()> {
        let start = clock(&self.start);
        let end = clock(&self.end);
        if start.is_none() || end.is_none() || start == end {
            return Err(CautError::Config(
                "notifications.quiet_hours requires distinct start and end times in HH:MM (00:00-23:59)".into(),
            ));
        }
        if self.timezone != "local" && self.timezone.parse::<chrono_tz::Tz>().is_err() {
            return Err(CautError::Config(
                "notifications.quiet_hours.timezone must be local or an IANA timezone such as America/New_York".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn contains(&self, now: DateTime<Utc>) -> bool {
        if !self.enabled {
            return false;
        }
        let (Some(start), Some(end)) = (clock(&self.start), clock(&self.end)) else {
            // Invocation configuration is validated before monitoring starts.
            return false;
        };
        let time = if self.timezone == "local" {
            now.with_timezone(&Local).time()
        } else if let Ok(zone) = self.timezone.parse::<chrono_tz::Tz>() {
            now.with_timezone(&zone).time()
        } else {
            return false;
        };
        // Convert instants to wall time instead of synthesizing ambiguous or
        // nonexistent local boundaries. Both repeated DST hours obey the rule.
        if start < end {
            time >= start && time < end
        } else {
            time >= start || time < end
        }
    }
}

fn clock(value: &str) -> Option<NaiveTime> {
    let bytes = value.as_bytes();
    (bytes.len() == 5
        && bytes[2] == b':'
        && [bytes[0], bytes[1], bytes[3], bytes[4]]
            .iter()
            .all(u8::is_ascii_digit))
    .then(|| NaiveTime::parse_from_str(value, "%H:%M").ok())
    .flatten()
}

pub(super) struct Scheduled<T> {
    pub alert: T,
    pub detected_at: DateTime<Utc>,
    deferred: bool,
}

impl<T> Scheduled<T> {
    pub fn deferred_at(&self) -> Option<DateTime<Utc>> {
        self.deferred.then_some(self.detected_at)
    }
}

pub(super) fn message(message: &str, deferred_at: Option<DateTime<Utc>>) -> String {
    deferred_at.map_or_else(
        || message.to_owned(),
        |at| {
            format!(
                "Deferred from {}: {message}",
                at.format("%Y-%m-%d %H:%M UTC")
            )
        },
    )
}

fn bounded<T: Serialize>(alert: &T) -> bool {
    serde_json::to_vec(alert).is_ok_and(|bytes| bytes.len() <= MAX_EVENT_BYTES)
}

fn fingerprint(value: &impl Serialize) -> Option<String> {
    serde_json::to_vec(value)
        .ok()
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
}

fn trim_queue<K: Clone + Ord, T>(pending: &mut BTreeMap<K, Scheduled<T>>) {
    while pending.len() > MAX_DEFERRED {
        let Some(oldest) = pending
            .iter()
            .min_by_key(|(_, entry)| entry.detected_at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        pending.remove(&oldest);
        tracing::debug!("Quiet-hours queue full; oldest deferred notification discarded");
    }
}

pub(super) fn urgent(alert: &QuotaAlert, config: &QuotaAlertConfig) -> bool {
    alert.used_percent >= 95.0
        || match alert.condition {
            AlertCondition::Threshold { percent } => {
                Some(&percent) == config.thresholds_percent.last()
            }
            AlertCondition::Forecast { within_minutes, .. } => {
                within_minutes <= config.forecast.urgent_minutes
            }
        }
}

type QuotaKey = (String, bool);

fn quota_key(alert: &QuotaAlert) -> QuotaKey {
    (
        hex::encode(Sha256::digest(alert.scope_key.as_bytes())),
        matches!(alert.condition, AlertCondition::Forecast { .. }),
    )
}

fn current_quotas(
    payloads: &[ProviderPayload],
    now: DateTime<Utc>,
) -> BTreeMap<String, Option<Reading>> {
    let mut current = BTreeMap::new();
    for payload in payloads {
        if payload.cache.is_some() || !fresh(payload.usage.updated_at, now) {
            continue;
        }
        let account = super::alert_account_key(payload);
        for reading in super::readings(payload, now) {
            let scope = serde_json::json!([account, reading.key]).to_string();
            let key = hex::encode(Sha256::digest(scope.as_bytes()));
            // Ambiguous observations must not validate a delayed message.
            current
                .entry(key)
                .and_modify(|value| *value = None)
                .or_insert(Some(reading));
        }
    }
    current
}

fn quota_still_applies(alert: &QuotaAlert, current: &Reading, now: DateTime<Utc>) -> bool {
    if !fresh(current.observed_at, now)
        || current.observed_at < alert.observed_at
        || !current.percent.is_finite()
        || current.percent < 0.0
        || current.reset != alert.resets_at
        || current.reset.is_some_and(|reset| reset <= now)
    {
        return false;
    }
    match alert.condition {
        AlertCondition::Threshold { percent } => current.percent >= f64::from(percent),
        AlertCondition::Forecast { within_minutes, .. } => current
            .forecast
            .and_then(measured_eta)
            .is_some_and(|seconds| seconds <= f64::from(within_minutes) * 60.0),
    }
}

#[derive(Default)]
pub(super) struct DeferredQuotas {
    pending: BTreeMap<QuotaKey, Scheduled<QuotaAlert>>,
}

impl DeferredQuotas {
    pub const fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
        }
    }

    pub fn select(
        &mut self,
        alerts: &[QuotaAlert],
        payloads: &[ProviderPayload],
        config: &QuotaAlertConfig,
        now: DateTime<Utc>,
    ) -> Vec<Scheduled<QuotaAlert>> {
        if !config.quiet_hours.enabled {
            self.pending.clear();
            return alerts
                .iter()
                .cloned()
                .map(|alert| Scheduled {
                    alert,
                    detected_at: now,
                    deferred: false,
                })
                .collect();
        }
        let quiet = config.quiet_hours.contains(now);
        let current = current_quotas(payloads, now);
        self.pending.retain(|(scope, _), item| {
            item.detected_at <= now
                && now - item.detected_at <= Duration::days(2)
                && current
                    .get(scope)
                    .and_then(Option::as_ref)
                    .is_some_and(|reading| quota_still_applies(&item.alert, reading, now))
        });
        let mut ready = Vec::new();
        for alert in alerts {
            let key = quota_key(alert);
            self.pending.remove(&key);
            let item = Scheduled {
                alert: alert.clone(),
                detected_at: now,
                deferred: false,
            };
            if !quiet || urgent(alert, config) {
                ready.push(item);
            } else if alert.scope_key.len() <= MAX_EVENT_BYTES
                && bounded(alert)
                && current
                    .get(&key.0)
                    .and_then(Option::as_ref)
                    .is_some_and(|reading| quota_still_applies(alert, reading, now))
            {
                self.pending.insert(key, item);
                trim_queue(&mut self.pending);
            }
        }
        if !quiet {
            ready.extend(
                std::mem::take(&mut self.pending)
                    .into_values()
                    .map(|mut item| {
                        item.deferred = true;
                        item
                    }),
            );
        }
        ready
    }
}

/// Only these private identities are retained alongside an immutable event.
/// Public account labels alone cannot identify a deferred quota budget.
enum BudgetObservation<'a> {
    Cost {
        provider: Option<&'a str>,
        providers: Vec<String>,
        cost: &'a CostBudgetStatus,
        observed_at: DateTime<Utc>,
    },
    Quota {
        provider: &'a str,
        quota: &'a QuotaBudgetStatus,
    },
}

impl BudgetObservation<'_> {
    fn key(&self, namespace: &str) -> Option<String> {
        match self {
            Self::Cost {
                provider,
                providers,
                cost,
                ..
            } => fingerprint(&(
                namespace,
                "cost",
                provider,
                providers,
                cost.window.period.name(),
                cost.window.start_inclusive.with_timezone(&Utc),
                cost.window.resets_at.with_timezone(&Utc),
                cost.limit_usd.to_bits(),
                cost.limit_source,
            )),
            Self::Quota { provider, quota } => fingerprint(&(
                namespace,
                "quota",
                provider,
                &quota.account_id,
                quota.account_id.is_none().then_some(&quota.account_label),
                &quota.source,
                quota.period.name(),
                quota.window_minutes,
                quota.window,
                &quota.scope,
                &quota.kind,
                quota.limit_percent.to_bits(),
                quota.limit_source,
            )),
        }
    }

    fn matches_event(&self, alert: &BudgetAlert) -> bool {
        match (self, &alert.details) {
            (
                Self::Cost {
                    provider,
                    providers,
                    cost,
                    ..
                },
                BudgetAlertDetails::Cost(details),
            ) => {
                *provider == alert.provider.as_deref()
                    && providers == &alert.providers
                    && alert.account.is_none()
                    && cost.window.period.name() == details.period.name()
                    && cost.window.start_inclusive == details.start_inclusive
                    && cost.window.resets_at == details.resets_at
                    && cost.limit_usd.to_bits() == details.limit_usd.to_bits()
                    && cost.known_cost_usd.to_bits() == details.known_cost_usd.to_bits()
                    && cost.health.name() == alert.health.name()
                    && cost.reached_threshold_percent == details.reached_threshold_percent
                    && cost.coverage_complete == details.coverage_complete
            }
            (Self::Quota { provider, quota }, BudgetAlertDetails::Quota(details)) => {
                Some(*provider) == alert.provider.as_deref()
                    && quota.account_label == alert.account
                    && quota.period.name() == details.period.name()
                    && quota.limit_percent.to_bits() == details.limit_percent.to_bits()
                    && quota.observed_at == details.observed_at
                    && quota.observed_used_percent.map(f64::to_bits)
                        == details.observed_used_percent.map(f64::to_bits)
                    && quota.resets_at == details.resets_at
                    && quota.window_minutes == details.window_minutes
                    && quota.window == details.window.as_deref()
                    && quota.scope == details.scope
                    && quota.health.name() == alert.health.name()
                    && BudgetQuotaEvidence::from(quota.evidence) == details.evidence
                    && quota.reached_threshold_percent == details.reached_threshold_percent
            }
            _ => false,
        }
    }

    fn confirms(&self, alert: &BudgetAlert, now: DateTime<Utc>) -> bool {
        match (self, &alert.details) {
            (
                Self::Cost {
                    cost, observed_at, ..
                },
                BudgetAlertDetails::Cost(details),
            ) => {
                fresh(*observed_at, now)
                    && now >= cost.window.start_inclusive
                    && now < cost.window.resets_at
                    && now < details.resets_at
                    && cost.health.name() == alert.health.name()
                    && same_threshold(
                        details.reached_threshold_percent,
                        cost.reached_threshold_percent,
                    )
                    && (cost.health != BudgetHealth::Unknown || !cost.coverage_complete)
            }
            (Self::Quota { quota, .. }, BudgetAlertDetails::Quota(details)) => {
                quota.health.name() == alert.health.name()
                    && quota.resets_at == details.resets_at
                    && quota.resets_at.is_none_or(|reset| reset > now)
                    && BudgetQuotaEvidence::from(quota.evidence) == details.evidence
                    && same_threshold(
                        details.reached_threshold_percent,
                        quota.reached_threshold_percent,
                    )
                    && if alert.health == BudgetAlertHealth::Unknown {
                        true
                    } else {
                        quota.observed_at.is_some_and(|at| {
                            fresh(at, now)
                                && details.observed_at.is_none_or(|previous| at >= previous)
                        }) && quota
                            .observed_used_percent
                            .is_some_and(|used| used.is_finite() && used >= 0.0)
                    }
            }
            _ => false,
        }
    }
}

const fn same_threshold(previous: Option<u8>, current: Option<u8>) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => current >= previous,
        (None, None) => true,
        _ => false,
    }
}

fn budget_observations(report: &BudgetReport) -> BTreeMap<String, Option<BudgetObservation<'_>>> {
    let mut readings = Vec::new();
    for provider in &report.providers {
        for cost in &provider.budgets {
            readings.push(BudgetObservation::Cost {
                provider: Some(&provider.provider),
                providers: Vec::new(),
                cost,
                observed_at: provider.observed_through_exclusive,
            });
        }
        for quota in &provider.quota_budgets {
            readings.push(BudgetObservation::Quota {
                provider: &provider.provider,
                quota,
            });
        }
    }
    if let Some(aggregate) = &report.aggregate {
        let mut providers = aggregate.providers.clone();
        providers.sort();
        providers.dedup();
        for cost in &aggregate.budgets {
            readings.push(BudgetObservation::Cost {
                provider: None,
                providers: providers.clone(),
                cost,
                observed_at: aggregate.observed_through_exclusive,
            });
        }
    }
    let mut current = BTreeMap::new();
    for reading in readings {
        if let Some(key) = reading.key(&report.config_path) {
            current
                .entry(key)
                .and_modify(|value| *value = None)
                .or_insert(Some(reading));
        }
    }
    current
}

#[derive(Default)]
pub(super) struct DeferredBudgets {
    pending: BTreeMap<String, Scheduled<BudgetAlert>>,
    last_report_at: Option<DateTime<Utc>>,
}

impl DeferredBudgets {
    pub fn select(
        &mut self,
        alerts: &[BudgetAlert],
        report: &BudgetReport,
        config: &QuietHoursConfig,
        now: DateTime<Utc>,
    ) -> Vec<Scheduled<BudgetAlert>> {
        if !config.enabled {
            self.pending.clear();
            return alerts
                .iter()
                .cloned()
                .map(|alert| Scheduled {
                    alert,
                    detected_at: report.generated_at,
                    deferred: false,
                })
                .collect();
        }
        if !fresh(report.generated_at, now)
            || self
                .last_report_at
                .is_some_and(|at| report.generated_at < at)
            || !report.configuration_present
        {
            self.pending.clear();
            return Vec::new();
        }
        self.last_report_at = Some(report.generated_at);
        let quiet = config.contains(now);
        let current = budget_observations(report);
        self.pending.retain(|key, item| {
            item.detected_at <= now
                && now - item.detected_at <= Duration::days(2)
                && current
                    .get(key)
                    .and_then(Option::as_ref)
                    .is_some_and(|reading| reading.confirms(&item.alert, now))
        });
        let mut ready = Vec::new();
        for alert in alerts {
            let mut matching = current.iter().filter(|(_, reading)| {
                reading
                    .as_ref()
                    .is_some_and(|reading| reading.matches_event(alert))
            });
            let first = matching.next();
            // Duplicate public labels can yield indistinguishable public
            // events. Refuse to borrow either account's private evidence.
            let selected = first.filter(|_| matching.next().is_none());
            if let Some((key, _)) = selected {
                self.pending.remove(key);
            }
            let item = Scheduled {
                alert: alert.clone(),
                detected_at: report.generated_at,
                deferred: false,
            };
            if !quiet || alert.is_critical() {
                ready.push(item);
            } else if bounded(alert)
                && let Some((key, Some(reading))) = selected
                && reading.confirms(alert, now)
            {
                self.pending.insert(key.clone(), item);
                trim_queue(&mut self.pending);
            }
        }
        if !quiet {
            ready.extend(
                std::mem::take(&mut self.pending)
                    .into_values()
                    .map(|mut item| {
                        item.deferred = true;
                        item
                    }),
            );
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::budget_alerts::BudgetAlertMonitor;
    use crate::core::budget_status::{
        BudgetPeriod, BudgetSettings, CostPeriod, ProviderBudgetStatus, QuotaEvidence,
    };
    use crate::core::budgets::BudgetPriority;
    use crate::core::models::{RateWindow, UsageCacheInfo, UsageSnapshot};
    use crate::core::prediction::{ForecastMethod, ForecastStatus, UsageForecast, UsageForecasts};
    use crate::core::quota_alerts::{AlertOrigin, QuotaAlerts};

    fn instant(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        instant("2026-12-07T13:30:00Z") + Duration::minutes(minutes)
    }

    fn config() -> QuotaAlertConfig {
        QuotaAlertConfig {
            enabled: true,
            cooldown_seconds: 3600,
            quiet_hours: QuietHoursConfig {
                enabled: true,
                start: "13:00".into(),
                end: "14:00".into(),
                timezone: "UTC".into(),
            },
            ..QuotaAlertConfig::default()
        }
    }

    fn payload(percent: f64, now: DateTime<Utc>) -> ProviderPayload {
        ProviderPayload {
            provider: "claude".into(),
            account: Some("work".into()),
            source: "oauth".into(),
            observation_scope: Some("private-credential-scope".into()),
            selected_account_id: Some("private-account-id".into()),
            version: None,
            cache: None,
            forecasts: None,
            status: None,
            usage: UsageSnapshot {
                primary: Some(RateWindow {
                    resets_at: Some(at(600)),
                    ..RateWindow::new(percent)
                }),
                updated_at: now,
                ..UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        }
    }

    #[test]
    fn configuration_is_opt_in_strict_and_preserves_default_serialization() {
        let defaults = QuotaAlertConfig::default();
        assert!(!defaults.quiet_hours.enabled);
        assert!(
            !serde_json::to_string(&defaults)
                .unwrap()
                .contains("quiet_hours")
        );
        let parsed: QuotaAlertConfig = toml::from_str(
            "enabled = true\n[quiet_hours]\nenabled = true\nstart = '22:00'\nend = '08:00'\ntimezone = 'America/New_York'",
        )
        .unwrap();
        parsed.validate().unwrap();
        for invalid in ["7:00", "24:00", "12:60", "12:00:00", "１２:00", " 12:00"] {
            let mut value = defaults.clone();
            value.quiet_hours.start = invalid.into();
            assert!(value.validate().is_err(), "{invalid}");
        }
        let mut value = defaults;
        value.quiet_hours.end.clone_from(&value.quiet_hours.start);
        assert!(value.validate().is_err());
        value.quiet_hours = parsed.quiet_hours;
        value.quiet_hours.timezone = "not/a/timezone".into();
        assert!(value.validate().is_err());
        value.quiet_hours.timezone = "local".into();
        value.validate().unwrap();
    }

    #[test]
    fn wall_clock_schedule_handles_overnight_boundaries_and_both_dst_occurrences() {
        let mut quiet = QuietHoursConfig {
            enabled: true,
            start: "22:00".into(),
            end: "08:00".into(),
            timezone: "America/New_York".into(),
        };
        for (time, expected) in [
            ("2026-11-01T01:59:59Z", false),
            ("2026-11-01T02:00:00Z", true),
            ("2026-11-01T05:30:00Z", true),
            ("2026-11-01T06:30:00Z", true),
            ("2026-11-01T12:59:59Z", true),
            ("2026-11-01T13:00:00Z", false),
        ] {
            assert_eq!(quiet.contains(instant(time)), expected, "{time}");
        }
        quiet.start = "01:00".into();
        quiet.end = "02:00".into();
        assert!(quiet.contains(instant("2026-11-01T05:30:00Z")));
        assert!(quiet.contains(instant("2026-11-01T06:30:00Z")));
        assert!(!quiet.contains(instant("2026-11-01T07:00:00Z")));
        quiet.start = "01:30".into();
        quiet.end = "03:30".into();
        assert!(!quiet.contains(instant("2026-03-08T06:29:59Z")));
        assert!(quiet.contains(instant("2026-03-08T06:30:00Z")));
        assert!(quiet.contains(instant("2026-03-08T07:00:00Z")));
        assert!(!quiet.contains(instant("2026-03-08T07:30:00Z")));
        let quiet = config().quiet_hours;
        assert!(!quiet.contains(at(-31)));
        assert!(quiet.contains(at(-30)));
        assert!(quiet.contains(at(29)));
        assert!(!quiet.contains(at(30)));
    }

    #[test]
    fn quota_warning_flushes_after_cooldown_without_rewriting_its_observation() {
        let config = config();
        let mut detector = QuotaAlerts::new(config.clone());
        let mut queue = DeferredQuotas::default();
        let first = payload(90.0, at(0));
        let detected = detector.observe(std::slice::from_ref(&first), at(0));
        assert_eq!(detected.len(), 1);
        assert!(queue.select(&detected, &[first], &config, at(0)).is_empty());
        let current = payload(91.0, at(30));
        let repeated = detector.observe(std::slice::from_ref(&current), at(30));
        assert!(repeated.is_empty());
        let delivered = queue.select(&repeated, std::slice::from_ref(&current), &config, at(30));
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].deferred_at(), Some(at(0)));
        assert_eq!(
            serde_json::to_value(&delivered[0].alert).unwrap(),
            serde_json::to_value(&detected[0]).unwrap()
        );
        assert!(queue.select(&[], &[current], &config, at(31)).is_empty());
    }

    #[test]
    fn recovery_reset_stale_cache_and_changed_identity_discard_deferred_quotas() {
        for case in [
            "recovery", "reset", "stale", "identity", "cache", "future", "missing", "nan",
        ] {
            let config = config();
            let mut detector = QuotaAlerts::new(config.clone());
            let mut queue = DeferredQuotas::default();
            let first = payload(90.0, at(0));
            let detected = detector.observe(std::slice::from_ref(&first), at(0));
            queue.select(&detected, &[first], &config, at(0));
            assert_eq!(queue.pending.len(), 1);
            let mut current = payload(90.0, at(30));
            match case {
                "recovery" => current.usage.primary.as_mut().unwrap().used_percent = 20.0,
                "reset" => current.usage.primary.as_mut().unwrap().resets_at = Some(at(20)),
                "stale" => current.usage.updated_at = at(-1440),
                "identity" => current.selected_account_id = Some("different-account".into()),
                "cache" => {
                    current.cache = Some(UsageCacheInfo {
                        cached_at: at(0),
                        age_seconds: 1800,
                        stale: false,
                        reason: "fallback".into(),
                        fetch_error: None,
                    });
                }
                "future" => current.usage.updated_at = at(31),
                "missing" => current.usage.primary = None,
                "nan" => current.usage.primary.as_mut().unwrap().used_percent = f64::NAN,
                _ => unreachable!(),
            }
            assert!(
                queue.select(&[], &[current], &config, at(30)).is_empty(),
                "{case}"
            );
            assert!(queue.pending.is_empty(), "{case}");
        }
    }

    #[test]
    fn critical_thresholds_and_urgent_forecasts_bypass_quiet_hours() {
        for (used, minutes, bypass) in [
            (99.0, None, true),
            (90.0, None, false),
            (50.0, Some(45.0), false),
            (50.0, Some(30.0), true),
            (50.0, Some(5.0), true),
        ] {
            let config = config();
            let mut current = payload(used, at(0));
            if let Some(minutes) = minutes {
                current.forecasts = Some(UsageForecasts {
                    forecast_as_of: at(0),
                    primary_forecast: Some(UsageForecast {
                        status: ForecastStatus::Exhausting,
                        method: Some(ForecastMethod::RecentHistory),
                        velocity_percent_per_hour: Some(20.0),
                        time_to_limit_seconds: Some(minutes * 60.0),
                        will_last_to_reset: Some(false),
                        historical_range: None,
                    }),
                    secondary_forecast: None,
                    tertiary_forecast: None,
                    scoped_forecasts: Vec::new(),
                    provider_cost_forecast: None,
                    history_error: None,
                });
            }
            let mut detector = QuotaAlerts::new(config.clone());
            let detected = detector.observe(std::slice::from_ref(&current), at(0));
            assert_eq!(detected.len(), 1);
            let mut queue = DeferredQuotas::default();
            let delivered = queue.select(&detected, &[current], &config, at(0));
            assert_eq!(delivered.len(), usize::from(bypass));
            assert_eq!(queue.pending.len(), usize::from(!bypass));
        }
    }

    #[test]
    fn quota_queue_coalesces_and_bounds_memory() {
        let config = config();
        let mut current: Vec<_> = (0..MAX_DEFERRED + 20)
            .map(|index| {
                let mut item = payload(90.0, at(0));
                item.selected_account_id = Some(format!("private-account-{index}"));
                item
            })
            .collect();
        let mut detector = QuotaAlerts::new(config.clone());
        let detected = detector.observe(&current, at(0));
        let mut queue = DeferredQuotas::default();
        assert!(queue.select(&detected, &current, &config, at(0)).is_empty());
        assert_eq!(queue.pending.len(), MAX_DEFERRED);
        assert!(queue.select(&detected, &current, &config, at(1)).is_empty());
        assert_eq!(queue.pending.len(), MAX_DEFERRED);
        for item in &mut current {
            item.usage.updated_at = at(30);
        }
        let delivered = queue.select(&[], &current, &config, at(30));
        assert_eq!(delivered.len(), MAX_DEFERRED);
        assert!(queue.pending.is_empty());
        for item in delivered {
            assert!(
                !serde_json::to_string(&item.alert)
                    .unwrap()
                    .contains("private-")
            );
        }
    }

    fn budget_report(path: &std::path::Path, now: DateTime<Utc>) -> BudgetReport {
        BudgetReport {
            schema_version: "caut.v1",
            command: "budget",
            generated_at: now,
            config_path: path.display().to_string(),
            configuration_present: true,
            settings: BudgetSettings::default(),
            health: BudgetHealth::Warning,
            providers: vec![ProviderBudgetStatus {
                provider: "claude".into(),
                health: BudgetHealth::Warning,
                source: "usageHistory",
                observed_through_exclusive: now,
                log_files: 1,
                undated_responses: 0,
                budgets: Vec::new(),
                quota_budgets: vec![QuotaBudgetStatus {
                    period: CostPeriod::Daily,
                    limit_percent: 80.0,
                    limit_source: BudgetPriority::ProviderSpecific,
                    account_id: Some("private-account-id".into()),
                    account_label: Some("work".into()),
                    source: Some("private-source".into()),
                    observed_at: Some(now),
                    window_minutes: 1440,
                    window: Some("primary"),
                    scope: None,
                    kind: None,
                    resets_at: Some(at(600)),
                    observed_used_percent: Some(60.0),
                    reached_threshold_percent: Some(75),
                    evidence: QuotaEvidence::Current,
                    health: BudgetHealth::Warning,
                }],
                unsupported_limits: Vec::new(),
                issues: Vec::new(),
            }],
            aggregate: None,
            note: "",
        }
    }

    #[test]
    fn budget_deferral_preserves_archived_event_and_requires_current_identity() {
        for case in [
            "unchanged",
            "account",
            "source",
            "recovery",
            "limit",
            "stale",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("budgets.toml");
            let history = directory.path().join("history.sqlite");
            let detector = BudgetAlertMonitor::open(&history, &path, AlertOrigin::Watch).unwrap();
            let first = budget_report(&path, at(0));
            let detected = detector.observe(&first).unwrap();
            assert_eq!(detected.len(), 1);
            let archived = serde_json::to_vec(&detected[0]).unwrap();
            let mut queue = DeferredBudgets::default();
            let quiet = config().quiet_hours;
            assert!(queue.select(&detected, &first, &quiet, at(0)).is_empty());
            assert_eq!(queue.pending.len(), 1);
            let mut current = budget_report(&path, at(30));
            let quota = &mut current.providers[0].quota_budgets[0];
            match case {
                "unchanged" => {}
                "account" => quota.account_id = Some("different-account".into()),
                "source" => quota.source = Some("different-source".into()),
                "recovery" => {
                    quota.health = BudgetHealth::Ok;
                    quota.observed_used_percent = Some(20.0);
                    quota.reached_threshold_percent = None;
                }
                "limit" => quota.limit_percent = 70.0,
                "stale" => {
                    quota.observed_at = Some(at(-1440));
                    quota.evidence = QuotaEvidence::Stale;
                    quota.health = BudgetHealth::Unknown;
                    quota.reached_threshold_percent = None;
                }
                _ => unreachable!(),
            }
            if case == "unchanged" {
                assert!(detector.observe(&current).unwrap().is_empty());
            }
            let delivered = queue.select(&[], &current, &quiet, at(30));
            assert_eq!(delivered.len(), usize::from(case == "unchanged"), "{case}");
            if let Some(item) = delivered.first() {
                assert_eq!(serde_json::to_vec(&item.alert).unwrap(), archived);
                assert_eq!(item.deferred_at(), Some(at(0)));
                assert!(!String::from_utf8_lossy(&archived).contains("private-"));
            }
            let connection = rusqlite::Connection::open(&history).unwrap();
            let count: i64 = connection
                .query_row("SELECT count(*) FROM budget_alert_events", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn ambiguous_budget_labels_do_not_borrow_other_accounts_and_critical_events_bypass() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("budgets.toml");
        let detector = BudgetAlertMonitor::open(
            &directory.path().join("history.sqlite"),
            &path,
            AlertOrigin::Watch,
        )
        .unwrap();
        let mut report = budget_report(&path, at(0));
        let mut other = report.providers[0].quota_budgets[0].clone();
        other.account_id = Some("another-private-id".into());
        report.providers[0].quota_budgets.push(other);
        let detected = detector.observe(&report).unwrap();
        assert_eq!(detected.len(), 2);
        let mut queue = DeferredBudgets::default();
        let quiet = config().quiet_hours;
        assert!(queue.select(&detected, &report, &quiet, at(0)).is_empty());
        assert!(queue.pending.is_empty());
        report.generated_at = at(1);
        report.health = BudgetHealth::Exceeded;
        report.providers[0].health = BudgetHealth::Exceeded;
        for quota in &mut report.providers[0].quota_budgets {
            quota.health = BudgetHealth::Exceeded;
            quota.observed_at = Some(at(1));
            quota.observed_used_percent = Some(90.0);
            quota.reached_threshold_percent = Some(95);
        }
        let detected = detector.observe(&report).unwrap();
        assert_eq!(detected.len(), 2);
        let delivered = queue.select(&detected, &report, &quiet, at(1));
        assert_eq!(delivered.len(), 2);
        assert!(delivered.iter().all(|item| item.deferred_at().is_none()));
    }

    fn cost_report(path: &std::path::Path, now: DateTime<Utc>) -> BudgetReport {
        let mut report = budget_report(path, now);
        let start = instant("2026-12-07T00:00:00Z").fixed_offset();
        report.providers[0].source = "localResponseLogs";
        report.providers[0].quota_budgets.clear();
        report.providers[0].budgets = vec![CostBudgetStatus {
            window: BudgetPeriod {
                period: CostPeriod::Daily,
                start_inclusive: start,
                resets_at: start + Duration::days(1),
            },
            limit_usd: 100.0,
            limit_source: BudgetPriority::ProviderSpecific,
            known_cost_usd: 80.0,
            spent_usd: Some(80.0),
            remaining_usd: Some(20.0),
            percent_used: Some(80.0),
            known_percent_used: Some(80.0),
            health: BudgetHealth::Warning,
            coverage_complete: true,
            priced_responses: 1,
            unpriced_responses: 0,
            unpriced_models: Vec::new(),
            reached_threshold_percent: Some(75),
            next_alert_percent: None,
            next_alert_cost_usd: None,
            remaining_to_next_alert_usd: None,
            forecast: None,
        }];
        report
    }

    #[test]
    fn cost_budget_deferral_cannot_cross_calendar_period_or_configuration_change() {
        for case in ["unchanged", "limit", "period"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("budgets.toml");
            let detector = BudgetAlertMonitor::open(
                &directory.path().join("history.sqlite"),
                &path,
                AlertOrigin::Watch,
            )
            .unwrap();
            let report = cost_report(&path, at(0));
            let detected = detector.observe(&report).unwrap();
            assert_eq!(detected.len(), 1);
            let mut queue = DeferredBudgets::default();
            let quiet = config().quiet_hours;
            assert!(queue.select(&detected, &report, &quiet, at(0)).is_empty());
            assert_eq!(queue.pending.len(), 1);
            let mut current = cost_report(&path, at(30));
            if case == "limit" {
                current.providers[0].budgets[0].limit_usd = 110.0;
            } else if case == "period" {
                current.providers[0].budgets[0].window.resets_at = at(29).fixed_offset();
            }
            let delivered = queue.select(&[], &current, &quiet, at(30));
            assert_eq!(delivered.len(), usize::from(case == "unchanged"), "{case}");
            if let Some(item) = delivered.first() {
                assert_eq!(
                    serde_json::to_value(&item.alert).unwrap(),
                    serde_json::to_value(&detected[0]).unwrap(),
                );
            }
        }
    }
}
