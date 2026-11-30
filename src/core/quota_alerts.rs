//! Account-scoped quota alerts from fresh observations and measured forecasts.
//!
//! Monitoring never turns stale data into a new warning or treats an elapsed
//! reset as current exhaustion. Delivery is separate from threshold tracking,
//! so watch mode and the daemon can share the same rules.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::models::{ProviderPayload, RateWindow};
use super::prediction::{ForecastMethod, ForecastStatus, UsageForecast, format_duration_secs};
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

/// Settings in `[notifications]`. Notifications are opt-in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaAlertConfig {
    pub enabled: bool,
    /// Increasing usage percentages, e.g. 70, 85, 95.
    pub thresholds_percent: Vec<u8>,
    /// Repeat an unchanged warning only after this many seconds.
    pub cooldown_seconds: u32,
    pub forecast: ForecastAlertConfig,
}

impl Default for QuotaAlertConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            thresholds_percent: vec![70, 85, 95],
            cooldown_seconds: 15 * 60,
            forecast: ForecastAlertConfig::default(),
        }
    }
}

/// Forecast warnings require measured recent history, not estimated window pace.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForecastAlertConfig {
    pub enabled: bool,
    pub warning_minutes: u32,
    pub urgent_minutes: u32,
    pub critical_minutes: u32,
}

impl Default for ForecastAlertConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            warning_minutes: 60,
            urgent_minutes: 30,
            critical_minutes: 10,
        }
    }
}

impl QuotaAlertConfig {
    /// Reject ambiguous thresholds and unbounded cooldowns before monitoring.
    ///
    /// # Errors
    /// Returns an error for unordered/out-of-range thresholds or cooldowns.
    pub fn validate(&self) -> Result<()> {
        if self.thresholds_percent.is_empty()
            || self
                .thresholds_percent
                .iter()
                .any(|v| !(1..=100).contains(v))
            || self.thresholds_percent.windows(2).any(|v| v[0] >= v[1])
        {
            return Err(CautError::Config(
                "notifications.thresholds_percent must be strictly increasing percentages between 1 and 100".into(),
            ));
        }
        if !(1..=86_400).contains(&self.cooldown_seconds) {
            return Err(CautError::Config(
                "notifications.cooldown_seconds must be between 1 and 86400".into(),
            ));
        }
        let f = &self.forecast;
        if f.critical_minutes == 0
            || f.critical_minutes >= f.urgent_minutes
            || f.urgent_minutes >= f.warning_minutes
            || f.warning_minutes > 1440
        {
            return Err(CautError::Config(
                "notifications.forecast requires 0 < critical_minutes < urgent_minutes < warning_minutes <= 1440".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AlertCondition {
    Threshold { percent: u8 },
    Forecast { within_minutes: u32, seconds: f64 },
}

/// A warning contains observations only, never credentials or automatic actions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlert {
    pub provider: String,
    pub account: Option<String>,
    pub quota: String,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub condition: AlertCondition,
}

impl QuotaAlert {
    pub(crate) fn message(&self) -> String {
        let account = self
            .account
            .as_deref()
            .map(|name| format!(" [{}]", safe_line(name)))
            .unwrap_or_default();
        let condition = match self.condition {
            AlertCondition::Threshold { percent } => format!("{percent}% threshold reached"),
            AlertCondition::Forecast {
                within_minutes,
                seconds,
            } => format!(
                "predicted limit in ~{} based on recent history ({within_minutes}m warning)",
                format_duration_secs(seconds)
            ),
        };
        let reset = self.resets_at.map_or_else(
            || "reset time unknown".to_string(),
            |time| format!("resets {}", time.to_rfc3339()),
        );
        format!(
            "[quota] {}{account} {}: {condition}; {:.1}% used; {reset}",
            safe_line(&self.provider),
            safe_line(&self.quota),
            self.used_percent
        )
    }
}

fn safe_line(value: &str) -> String {
    let mut line = String::new();
    for character in value.chars() {
        if character.is_control() {
            line.extend(character.escape_default());
        } else {
            line.push(character);
        }
    }
    line
}

#[derive(Default)]
struct Signal {
    level: Option<usize>,
    last_sent: Option<DateTime<Utc>>,
}

impl Signal {
    fn notify(&mut self, level: Option<usize>, now: DateTime<Utc>, cooldown: Duration) -> bool {
        let Some(level) = level else {
            self.level = None;
            self.last_sent = None;
            return false;
        };
        let due = self.level.is_none_or(|previous| level > previous)
            || self.last_sent.is_none_or(|sent| now - sent >= cooldown);
        self.level = Some(level);
        if due {
            self.last_sent = Some(now);
        }
        due
    }
}

struct QuotaState {
    reset: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    threshold: Signal,
    forecast: Signal,
}

struct Reading {
    key: String,
    label: String,
    percent: f64,
    reset: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
    forecast: Option<UsageForecast>,
}

/// Per-monitor state. Absent/failed accounts keep their cooldown state; successful
/// recovery or a new quota period rearms warnings without affecting other accounts.
#[derive(Default)]
pub struct QuotaAlerts {
    config: QuotaAlertConfig,
    states: BTreeMap<(String, String), QuotaState>,
}

impl QuotaAlerts {
    pub(crate) const fn new(config: QuotaAlertConfig) -> Self {
        Self {
            config,
            states: BTreeMap::new(),
        }
    }

    pub(crate) fn observe(
        &mut self,
        payloads: &[ProviderPayload],
        now: DateTime<Utc>,
    ) -> Vec<QuotaAlert> {
        if !self.config.enabled {
            return Vec::new();
        }
        self.states
            .retain(|_, state| now - state.last_seen < Duration::days(1));
        let mut alerts = Vec::new();
        for payload in payloads {
            if payload.cache.is_some() || !fresh(payload.usage.updated_at, now) {
                continue;
            }
            let identity = payload.usage.identity.as_ref();
            // JSON framing distinguishes labels/organizations containing separators.
            let account_key = serde_json::json!([
                payload.provider,
                payload.source,
                payload.account,
                identity.and_then(|value| value.account_email.as_deref()),
                identity.and_then(|value| value.account_organization.as_deref()),
            ])
            .to_string();
            for reading in readings(payload, now) {
                if !reading.percent.is_finite()
                    || reading.percent < 0.0
                    || !fresh(reading.observed_at, now)
                    || reading.reset.is_some_and(|reset| reset <= now)
                {
                    continue;
                }
                let key = (account_key.clone(), reading.key.clone());
                if self
                    .states
                    .get(&key)
                    .is_some_and(|state| reading.observed_at <= state.observed_at)
                {
                    continue;
                }
                let state = self.states.entry(key).or_insert_with(|| QuotaState {
                    reset: reading.reset,
                    observed_at: reading.observed_at,
                    last_seen: now,
                    threshold: Signal::default(),
                    forecast: Signal::default(),
                });
                if let Some(reset) = reading.reset {
                    if state.reset.is_some_and(|previous| {
                        previous != reset && previous <= reading.observed_at
                    }) {
                        state.threshold = Signal::default();
                        state.forecast = Signal::default();
                    }
                    // Missing reset metadata must not erase a known boundary.
                    state.reset = Some(reset);
                }
                state.observed_at = reading.observed_at;
                state.last_seen = now;
                let cooldown = Duration::seconds(i64::from(self.config.cooldown_seconds));
                let level = self
                    .config
                    .thresholds_percent
                    .iter()
                    .rposition(|threshold| reading.percent >= f64::from(*threshold));
                let mut conditions = Vec::new();
                if state.threshold.notify(level, now, cooldown)
                    && let Some(level) = level
                {
                    conditions.push(AlertCondition::Threshold {
                        percent: self.config.thresholds_percent[level],
                    });
                }
                if let Some(condition) = forecast_condition(
                    &self.config.forecast,
                    &mut state.forecast,
                    reading.forecast,
                    now,
                    cooldown,
                ) {
                    conditions.push(condition);
                }
                for condition in conditions {
                    alerts.push(QuotaAlert {
                        provider: payload.provider.clone(),
                        account: payload
                            .account
                            .clone()
                            .or_else(|| identity.and_then(|value| value.account_email.clone())),
                        quota: reading.label.clone(),
                        used_percent: reading.percent,
                        resets_at: reading.reset,
                        condition,
                    });
                }
            }
        }
        alerts
    }
}

fn forecast_condition(
    config: &ForecastAlertConfig,
    signal: &mut Signal,
    prediction: Option<UsageForecast>,
    now: DateTime<Utc>,
    cooldown: Duration,
) -> Option<AlertCondition> {
    if !config.enabled {
        return None;
    }
    // Missing/invalid history is not evidence of recovery and must not rearm
    // an already emitted warning. Only a fresh, measured forecast changes it.
    let prediction = prediction.filter(|value| {
        value.method == Some(ForecastMethod::RecentHistory)
            && matches!(
                value.status,
                ForecastStatus::Exhausting | ForecastStatus::Sustainable
            )
    })?;
    let seconds = measured_eta(prediction);
    if prediction.status == ForecastStatus::Exhausting && seconds.is_none() {
        return None;
    }
    let minutes = [
        config.warning_minutes,
        config.urgent_minutes,
        config.critical_minutes,
    ];
    let level = seconds.and_then(|seconds| {
        minutes
            .iter()
            .rposition(|minutes| seconds <= f64::from(*minutes) * 60.0)
    });
    if signal.notify(level, now, cooldown)
        && let (Some(level), Some(seconds)) = (level, seconds)
    {
        return Some(AlertCondition::Forecast {
            within_minutes: minutes[level],
            seconds,
        });
    }
    None
}

fn fresh(observed: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    observed <= now
        && (now - observed).num_seconds()
            <= i64::try_from(DEFAULT_OFFLINE_TTL_SECS).unwrap_or(i64::MAX)
}

fn measured_eta(forecast: UsageForecast) -> Option<f64> {
    if forecast.status != ForecastStatus::Exhausting
        || forecast.method != Some(ForecastMethod::RecentHistory)
        || forecast.will_last_to_reset == Some(true)
        || !forecast
            .velocity_percent_per_hour
            .is_some_and(|v| v.is_finite() && v > 0.0)
    {
        return None;
    }
    forecast
        .time_to_limit_seconds
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
}

fn readings(payload: &ProviderPayload, now: DateTime<Utc>) -> Vec<Reading> {
    let forecast = payload.forecasts.as_ref().filter(|value| {
        value.history_error.is_none()
            && fresh(value.forecast_as_of, now)
            && value.forecast_as_of >= payload.usage.updated_at
    });
    let mut readings = Vec::new();
    for (label, window) in [
        ("primary", &payload.usage.primary),
        ("secondary", &payload.usage.secondary),
        ("tertiary", &payload.usage.tertiary),
    ] {
        if let Some(window) = window {
            if mirrors_scoped_window(payload, label, window) {
                continue;
            }
            readings.push(Reading {
                key: label.to_string(),
                label: label.to_string(),
                percent: window.used_percent,
                reset: window.resets_at,
                observed_at: payload.usage.updated_at,
                forecast: (label == "primary")
                    .then(|| forecast.and_then(|value| value.primary_forecast))
                    .flatten(),
            });
        }
    }
    // Duplicate provider scope labels must not hide a more exhausted quota.
    let mut scoped = BTreeMap::<String, Reading>::new();
    for scope in &payload.usage.scoped {
        if scope.window.resets_at.is_some_and(|reset| reset <= now) {
            continue;
        }
        let key = serde_json::json!([
            "scoped",
            scope.label,
            scope.kind,
            scope.window.window_minutes
        ])
        .to_string();
        let reading = Reading {
            key: key.clone(),
            label: scope.kind.as_ref().map_or_else(
                || scope.label.clone(),
                |kind| format!("{} ({kind})", scope.label),
            ),
            percent: scope.window.used_percent,
            reset: scope.window.resets_at,
            observed_at: payload.usage.updated_at,
            forecast: forecast
                .and_then(|value| {
                    value.scoped_forecasts.iter().find(|value| {
                        value.scope == *scope && value.reason.is_none() && value.sample_count >= 3
                    })
                })
                .map(|value| value.forecast),
        };
        if !reading.percent.is_finite() || reading.percent < 0.0 {
            continue;
        }
        match scoped.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(reading);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                // An ambiguous duplicate can support a threshold warning, but not a forecast.
                if reading.percent > entry.get().percent {
                    entry.insert(reading);
                }
                entry.get_mut().forecast = None;
            }
        }
    }
    readings.extend(scoped.into_values());
    if let Some(budget) = &payload.usage.provider_cost
        && budget.limit.is_finite()
        && budget.limit > 0.0
        && budget.used.is_finite()
        && budget.used >= 0.0
        && let Some(percent) = budget.used_percent()
    {
        readings.push(Reading {
            key: serde_json::json!(["budget", budget.currency_code, budget.period, budget.limit])
                .to_string(),
            label: format!(
                "{} {} budget",
                budget.period.as_deref().unwrap_or("current"),
                budget.currency_code
            ),
            percent,
            reset: budget.resets_at,
            observed_at: budget.updated_at,
            forecast: forecast
                .and_then(|value| value.provider_cost_forecast.as_ref())
                .filter(|value| {
                    value.budget == *budget && value.reason.is_none() && value.sample_count >= 3
                })
                .map(|value| value.forecast),
        });
    }
    readings
}

fn mirrors_scoped_window(payload: &ProviderPayload, slot: &str, window: &RateWindow) -> bool {
    payload.usage.scoped.iter().any(|scope| {
        if scope.window != *window {
            return false;
        }
        // These providers deliberately copy named quotas into summary slots.
        // Equal values from unrelated providers or categories remain separate.
        match payload.provider.as_str() {
            "gemini" => {
                let label = scope.label.to_ascii_lowercase();
                let expected_slot = if label.contains("flash-lite") {
                    "tertiary"
                } else if label.contains("flash") {
                    "secondary"
                } else if label.contains("pro") {
                    "primary"
                } else {
                    return false;
                };
                slot == expected_slot
            }
            "copilot" => matches!(
                (slot, scope.kind.as_deref()),
                ("primary", Some("premium_models" | "premium_interactions"))
                    | ("secondary", Some("chat"))
            ),
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{RateWindow, ScopedWindow, UsageCacheInfo, UsageSnapshot};
    use crate::core::prediction::UsageForecasts;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn monitor() -> QuotaAlerts {
        QuotaAlerts::new(QuotaAlertConfig {
            enabled: true,
            ..QuotaAlertConfig::default()
        })
    }

    fn payload(percent: f64, at: DateTime<Utc>) -> ProviderPayload {
        ProviderPayload {
            provider: "claude".into(),
            account: Some("work".into()),
            source: "oauth".into(),
            version: None,
            cache: None,
            forecasts: None,
            status: None,
            usage: UsageSnapshot {
                primary: Some(RateWindow {
                    resets_at: Some(now() + Duration::hours(5)),
                    ..RateWindow::new(percent)
                }),
                updated_at: at,
                ..UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        }
    }

    fn forecast(seconds: f64, method: ForecastMethod, at: DateTime<Utc>) -> UsageForecasts {
        UsageForecasts {
            forecast_as_of: at,
            primary_forecast: Some(UsageForecast {
                status: ForecastStatus::Exhausting,
                method: Some(method),
                velocity_percent_per_hour: Some(20.0),
                time_to_limit_seconds: Some(seconds),
                will_last_to_reset: Some(false),
            }),
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        }
    }

    #[test]
    fn threshold_escalation_cooldown_and_recovery_are_per_account() {
        let mut monitor = monitor();
        assert!(monitor.observe(&[payload(69.9, now())], now()).is_empty());
        let at = now() + Duration::seconds(1);
        let first = monitor.observe(&[payload(70.0, at)], at);
        assert!(matches!(
            first[0].condition,
            AlertCondition::Threshold { percent: 70 }
        ));
        let at = now() + Duration::seconds(2);
        assert!(monitor.observe(&[payload(80.0, at)], at).is_empty());
        let at = now() + Duration::seconds(3);
        assert_eq!(monitor.observe(&[payload(85.0, at)], at).len(), 1);
        let mut other = payload(85.0, at);
        other.account = Some("personal".into());
        assert_eq!(monitor.observe(&[other], at).len(), 1);
        let at = now() + Duration::seconds(903);
        assert_eq!(monitor.observe(&[payload(89.0, at)], at).len(), 1);
        let at = at + Duration::seconds(1);
        assert!(monitor.observe(&[payload(30.0, at)], at).is_empty());
        let at = at + Duration::seconds(1);
        assert_eq!(monitor.observe(&[payload(70.0, at)], at).len(), 1);
    }

    #[test]
    fn resets_rearm_but_elapsed_resets_and_replayed_observations_do_not_alert() {
        let mut monitor = monitor();
        monitor.config.cooldown_seconds = 86_400;
        let original = payload(95.0, now());
        assert_eq!(
            monitor
                .observe(std::slice::from_ref(&original), now())
                .len(),
            1
        );
        assert!(
            monitor
                .observe(&[original], now() + Duration::minutes(15))
                .is_empty()
        );
        let at = now() + Duration::seconds(1);
        let mut next = payload(95.0, at);
        next.usage.primary.as_mut().unwrap().resets_at = Some(at + Duration::hours(5));
        assert!(monitor.observe(&[next], at).is_empty());
        let at = now() + Duration::seconds(2);
        let mut missing_reset = payload(95.0, at);
        missing_reset.usage.primary.as_mut().unwrap().resets_at = None;
        assert!(monitor.observe(&[missing_reset], at).is_empty());
        let at = now() + Duration::hours(5) + Duration::seconds(2);
        let mut next_period = payload(95.0, at);
        next_period.usage.primary.as_mut().unwrap().resets_at = Some(at + Duration::hours(5));
        assert_eq!(monitor.observe(&[next_period], at).len(), 1);
        let at = at + Duration::seconds(1);
        let mut elapsed = payload(100.0, at);
        elapsed.usage.primary.as_mut().unwrap().resets_at = Some(at);
        assert!(monitor.observe(&[elapsed], at).is_empty());
    }

    #[test]
    fn cached_future_and_invalid_data_cannot_alert_or_rearm() {
        let mut monitor = monitor();
        assert_eq!(monitor.observe(&[payload(90.0, now())], now()).len(), 1);
        let at = now() + Duration::seconds(1);
        let mut cached = payload(10.0, at);
        cached.cache = Some(UsageCacheInfo {
            cached_at: now(),
            age_seconds: 1,
            stale: false,
            reason: "fallback".into(),
            fetch_error: Some("network failure".into()),
        });
        assert!(monitor.observe(&[cached], at).is_empty());
        let at = at + Duration::seconds(1);
        assert!(monitor.observe(&[payload(90.0, at)], at).is_empty());
        for value in [f64::NAN, f64::INFINITY, -1.0] {
            assert!(
                self::monitor()
                    .observe(&[payload(value, at)], at)
                    .is_empty()
            );
        }
        assert!(
            monitor
                .observe(&[payload(100.0, at + Duration::seconds(1))], at)
                .is_empty()
        );
        assert!(
            monitor
                .observe(&[payload(100.0, at - Duration::days(1))], at)
                .is_empty()
        );
    }

    #[test]
    fn all_windows_and_duplicate_scopes_keep_their_own_alerts() {
        let mut current = payload(10.0, now());
        current.usage.secondary = Some(RateWindow::new(86.0));
        current.usage.tertiary = Some(RateWindow::new(97.0));
        let scope = ScopedWindow {
            label: "Opus".into(),
            kind: Some("weekly".into()),
            severity: None,
            is_active: false,
            window: RateWindow::new(30.0),
        };
        current.usage.scoped = vec![
            scope.clone(),
            ScopedWindow {
                window: RateWindow::new(100.0),
                ..scope
            },
        ];
        let alerts = monitor().observe(&[current], now());
        assert_eq!(alerts.len(), 3);
        assert_eq!(alerts[2].quota, "Opus (weekly)");
        assert_eq!(alerts[2].used_percent, 100.0);
    }

    #[test]
    fn mirrored_provider_slots_alert_once_without_merging_independent_quotas() {
        for (provider, label, kind) in [
            ("gemini", "gemini-pro", "requests"),
            ("copilot", "Premium requests", "premium_interactions"),
        ] {
            let mut current = payload(90.0, now());
            current.provider = provider.into();
            current.usage.scoped.push(ScopedWindow {
                label: label.into(),
                kind: Some(kind.into()),
                severity: None,
                is_active: false,
                window: current.usage.primary.clone().unwrap(),
            });
            let alerts = monitor().observe(std::slice::from_ref(&current), now());
            assert_eq!(alerts.len(), 1, "{provider}");
            assert!(alerts[0].quota.starts_with(label));

            // The same values do not establish shared quota semantics.
            current.provider = "claude".into();
            assert_eq!(
                monitor()
                    .observe(std::slice::from_ref(&current), now())
                    .len(),
                2
            );
            current.provider = provider.into();
            current.usage.scoped[0].label = "Unrelated".into();
            current.usage.scoped[0].kind = Some("other".into());
            assert_eq!(monitor().observe(&[current], now()).len(), 2);
        }
    }

    #[test]
    fn forecast_alerts_require_measured_history_and_escalate() {
        let mut monitor = monitor();
        let mut current = payload(50.0, now());
        current.forecasts = Some(forecast(45.0 * 60.0, ForecastMethod::WindowPace, now()));
        assert!(monitor.observe(&[current], now()).is_empty());
        for (offset, minutes, expected) in [(1, 45.0, 60), (2, 25.0, 30), (3, 5.0, 10)] {
            let at = now() + Duration::seconds(offset);
            let mut current = payload(50.0, at);
            current.forecasts = Some(forecast(minutes * 60.0, ForecastMethod::RecentHistory, at));
            let alerts = monitor.observe(&[current], at);
            assert_eq!(alerts.len(), 1);
            assert!(
                matches!(alerts[0].condition, AlertCondition::Forecast { within_minutes, .. } if within_minutes == expected)
            );
        }
        let at = now() + Duration::seconds(4);
        let mut current = payload(50.0, at);
        let mut prediction = forecast(5.0 * 60.0, ForecastMethod::RecentHistory, at);
        prediction.history_error = Some("ambiguous account".into());
        current.forecasts = Some(prediction);
        assert!(monitor.observe(&[current], at).is_empty());
    }

    #[test]
    fn unavailable_or_invalid_forecasts_do_not_rearm_the_same_warning() {
        let mut monitor = monitor();
        for (offset, invalid) in [(0, false), (1, true), (2, false)] {
            let at = now() + Duration::seconds(offset);
            let mut current = payload(50.0, at);
            let mut prediction = forecast(5.0 * 60.0, ForecastMethod::RecentHistory, at);
            if invalid {
                prediction
                    .primary_forecast
                    .as_mut()
                    .unwrap()
                    .time_to_limit_seconds = None;
            }
            current.forecasts = Some(prediction);
            assert_eq!(
                monitor.observe(&[current], at).len(),
                usize::from(offset == 0)
            );
        }
    }

    #[test]
    fn capped_provider_spending_uses_its_own_observation_time_and_period() {
        let mut current = payload(1.0, now());
        current.usage.provider_cost = Some(crate::core::models::ProviderCostSnapshot {
            used: 90.0,
            limit: 100.0,
            currency_code: "credits".into(),
            period: Some("Monthly".into()),
            resets_at: None,
            updated_at: now(),
        });
        let alerts = monitor().observe(std::slice::from_ref(&current), now());
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].quota, "Monthly credits budget");
        current.usage.provider_cost.as_mut().unwrap().updated_at = now() - Duration::days(1);
        assert!(
            monitor()
                .observe(std::slice::from_ref(&current), now())
                .is_empty()
        );
        current.usage.provider_cost.as_mut().unwrap().updated_at = now();
        current.usage.provider_cost.as_mut().unwrap().limit = 0.0;
        assert!(monitor().observe(&[current], now()).is_empty());
    }

    #[test]
    fn opt_in_validation_and_safe_messages() {
        assert!(
            QuotaAlerts::new(QuotaAlertConfig::default())
                .observe(&[payload(100.0, now())], now())
                .is_empty()
        );
        let mut config = QuotaAlertConfig::default();
        for values in [vec![], vec![0], vec![101], vec![80, 70], vec![70, 70]] {
            config.thresholds_percent = values;
            assert!(config.validate().is_err());
        }
        let config: QuotaAlertConfig =
            toml::from_str("enabled = true\nthresholds_percent = [80, 95]\ncooldown_seconds = 60")
                .unwrap();
        assert!(config.validate().is_ok());
        let mut current = payload(100.0, now());
        current.account = Some("account\n\u{1b}[31m".into());
        let message = monitor().observe(&[current], now())[0].message();
        assert!(!message.contains('\n'));
        assert!(!message.contains('\u{1b}'));
    }
}
