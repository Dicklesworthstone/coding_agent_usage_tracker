//! Account-scoped quota alerts from fresh observations and measured forecasts.
//!
//! Monitoring never turns stale data into a new warning or treats an elapsed
//! reset as current exhaustion. Delivery is separate from threshold tracking,
//! so watch mode and the daemon can share the same rules.

mod desktop;
mod monitor;
mod schedule;
mod webhook;

pub use monitor::{QuotaAlertMonitor, QuotaAlertPermit, QuotaAlertSink};
pub use schedule::QuietHoursConfig;
pub use webhook::WebhookConfig;

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::models::{ProviderPayload, RateWindow};
use super::prediction::{ForecastMethod, ForecastStatus, UsageForecast, format_duration_secs};
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;
use crate::storage::{AppPaths, HistoryStore};

const HISTORY_RETRY_MIN: std::time::Duration = std::time::Duration::from_secs(5);
const HISTORY_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_PENDING_ALERTS: usize = 4096;
const MAX_PENDING_ALERT_BYTES: usize = 4 * 1024 * 1024;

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
    #[serde(skip_serializing_if = "NotificationChannels::is_empty")]
    pub channels: NotificationChannels,
    #[serde(skip_serializing_if = "QuietHoursConfig::is_default")]
    pub quiet_hours: QuietHoursConfig,
}

/// Additional delivery destinations. Terminal warnings remain available.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationChannels {
    pub desktop: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<WebhookConfig>,
}

impl NotificationChannels {
    const fn is_empty(&self) -> bool {
        !self.desktop && self.webhooks.is_empty()
    }
}

impl Default for QuotaAlertConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            thresholds_percent: vec![70, 85, 95],
            cooldown_seconds: 15 * 60,
            forecast: ForecastAlertConfig::default(),
            channels: NotificationChannels::default(),
            quiet_hours: QuietHoursConfig::default(),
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
        webhook::validate(&self.channels.webhooks)?;
        self.quiet_hours.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AlertCondition {
    Threshold { percent: u8 },
    Forecast { within_minutes: u32, seconds: f64 },
}

/// A warning contains observations only, never credentials or automatic actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAlert {
    pub provider: String,
    pub source: String,
    pub account: Option<String>,
    pub quota: String,
    pub observed_at: DateTime<Utc>,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub condition: AlertCondition,
    /// Account/source/quota identity for idempotent storage, never exported.
    #[serde(skip)]
    pub(crate) scope_key: String,
}

/// The monitor that detected an alert; this is not a delivery receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertOrigin {
    Watch,
    Daemon,
}

impl AlertOrigin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Watch => "watch",
            Self::Daemon => "daemon",
        }
    }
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

#[derive(Clone, Default, Serialize, Deserialize)]
struct Signal {
    level: Option<usize>,
    last_sent: Option<DateTime<Utc>>,
    /// A delayed old observation must not count as a new-window delivery.
    #[serde(default)]
    last_sent_observed_at: Option<DateTime<Utc>>,
    /// Only an actual threshold or measured forecast evaluation advances this.
    #[serde(default)]
    observed_at: Option<DateTime<Utc>>,
}

impl Signal {
    fn notify(
        &mut self,
        level: Option<usize>,
        observed_at: DateTime<Utc>,
        now: DateTime<Utc>,
        cooldown: Duration,
    ) -> bool {
        self.observed_at = Some(observed_at);
        let Some(level) = level else {
            self.level = None;
            self.last_sent = None;
            self.last_sent_observed_at = None;
            return false;
        };
        let due = self.level.is_none_or(|previous| level > previous)
            || self.last_sent.is_none_or(|sent| now - sent >= cooldown);
        self.level = Some(level);
        if due {
            self.last_sent = Some(now);
            self.last_sent_observed_at = Some(observed_at);
        }
        due
    }

    fn merge(&mut self, mut previous: Self) {
        if previous.observed_at > self.observed_at {
            std::mem::swap(self, &mut previous);
        }
        // A newer recovery must remain cleared. An active condition retains
        // the latest delivery even when another monitor observed newer usage.
        if self.level.is_some()
            && (previous.last_sent, previous.last_sent_observed_at)
                > (self.last_sent, self.last_sent_observed_at)
        {
            self.last_sent = previous.last_sent;
            self.last_sent_observed_at = previous.last_sent_observed_at;
        }
    }

    fn discard_before(&mut self, boundary: DateTime<Utc>) {
        if self.observed_at.is_none_or(|observed| observed < boundary) {
            *self = Self::default();
        } else if self.last_sent.is_some_and(|sent| sent < boundary)
            || self
                .last_sent_observed_at
                .is_some_and(|observed| observed < boundary)
        {
            self.last_sent = None;
            self.last_sent_observed_at = None;
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct QuotaState {
    reset: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    threshold: Signal,
    forecast: Signal,
}

/// Versioned cooldown state. A vector preserves tuple keys in JSON without
/// using concatenated labels that could collide across accounts or quotas.
#[derive(Serialize, Deserialize)]
pub struct QuotaAlertCheckpoint {
    version: u32,
    /// Distinguish legacy missing timestamps from a never-evaluated forecast.
    #[serde(default)]
    signal_observations: bool,
    states: Vec<((String, String), QuotaState)>,
}

/// An already delivered detection awaiting durable history, not another delivery.
pub struct PendingQuotaAlert {
    pub detected_at: DateTime<Utc>,
    pub alert: QuotaAlert,
}

impl PendingQuotaAlert {
    fn retained_bytes(alert: &QuotaAlert) -> usize {
        [
            std::mem::size_of::<Self>(),
            alert.provider.len(),
            alert.source.len(),
            alert.account.as_ref().map_or(0, String::len),
            alert.quota.len(),
            alert.scope_key.len(),
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
    }
}

struct AlertPersistence {
    history: Option<HistoryStore>,
    path: Option<PathBuf>,
    config_key: String,
    origin: AlertOrigin,
    retry_at: Option<Instant>,
    retry_delay: std::time::Duration,
    pending: VecDeque<PendingQuotaAlert>,
    pending_bytes: usize,
    dropped: usize,
}

impl AlertPersistence {
    fn retain(&mut self, alerts: &[QuotaAlert], detected_at: DateTime<Utc>) {
        let dropped_before = self.dropped;
        for alert in alerts {
            let bytes = PendingQuotaAlert::retained_bytes(alert);
            if bytes > MAX_PENDING_ALERT_BYTES {
                self.dropped = self.dropped.saturating_add(1);
                continue;
            }
            while self.pending.len() >= MAX_PENDING_ALERTS
                || self.pending_bytes.saturating_add(bytes) > MAX_PENDING_ALERT_BYTES
            {
                let Some(oldest) = self.pending.pop_front() else {
                    break;
                };
                self.pending_bytes -= PendingQuotaAlert::retained_bytes(&oldest.alert);
                self.dropped = self.dropped.saturating_add(1);
            }
            self.pending.push_back(PendingQuotaAlert {
                detected_at,
                alert: alert.clone(),
            });
            self.pending_bytes += bytes;
        }
        if dropped_before == 0 && self.dropped > 0 {
            tracing::warn!(
                "Quota alert history recovery buffer is full; some detections cannot be retained, while live alerts and cooldowns continue"
            );
        }
    }

    fn retry_later(&mut self) -> std::time::Duration {
        let delay = self.retry_delay;
        self.retry_at = Some(Instant::now() + delay);
        self.retry_delay = delay.saturating_mul(2).min(HISTORY_RETRY_MAX);
        // Reopen a configured path after recovery; an old connection may refer
        // to a replaced database or an unavailable filesystem.
        if self.path.is_some() {
            self.history = None;
        }
        delay
    }

    fn recovered(&mut self) {
        if self.retry_at.is_some() {
            tracing::info!(
                pending_detections = self.pending.len(),
                dropped_detections = self.dropped,
                "Quota alert history recovered; cooldowns and pending detections are saved"
            );
        }
        self.retry_at = None;
        self.retry_delay = HISTORY_RETRY_MIN;
        self.pending.clear();
        self.pending_bytes = 0;
        self.dropped = 0;
    }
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
    persistence: Option<AlertPersistence>,
    desktop: Option<Arc<desktop::DesktopDelivery>>,
    webhooks: Option<Arc<webhook::WebhookDelivery>>,
    deferred: schedule::DeferredQuotas,
}

/// Budget detections use the same bounded native and webhook transports as
/// provider quota alerts. Detection persistence remains owned by the budget
/// monitor; a successful submission is not a remote delivery receipt.
#[derive(Clone)]
pub struct BudgetAlertDelivery {
    desktop: Option<Arc<desktop::DesktopDelivery>>,
    webhooks: Option<Arc<webhook::WebhookDelivery>>,
    quiet_hours: QuietHoursConfig,
    deferred: Arc<Mutex<schedule::DeferredBudgets>>,
}

impl BudgetAlertDelivery {
    pub(crate) fn submit(
        &self,
        alerts: &[crate::core::budget_alerts::BudgetAlert],
        report: &crate::core::budget_status::BudgetReport,
    ) {
        if self.desktop.is_none() && self.webhooks.is_none() {
            return;
        }
        let deliveries = self
            .deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .select(alerts, report, &self.quiet_hours, Utc::now());
        for delivery in deliveries {
            let alert = std::slice::from_ref(&delivery.alert);
            if let Some(desktop) = &self.desktop {
                desktop.submit_budgets(alert, delivery.deferred_at());
            }
            if let Some(webhooks) = &self.webhooks {
                webhooks.submit_budgets(
                    alert,
                    delivery.detected_at,
                    delivery.deferred_at().is_some(),
                );
            }
        }
    }
}

impl QuotaAlerts {
    pub(crate) const fn new(config: QuotaAlertConfig) -> Self {
        Self {
            config,
            states: BTreeMap::new(),
            persistence: None,
            desktop: None,
            webhooks: None,
            deferred: schedule::DeferredQuotas::new(),
        }
    }

    /// Persist detections and cooldowns in the ordinary usage-history database.
    /// Disabled notifications do not open/create storage. If storage is
    /// unavailable, monitoring continues in memory and retries with bounded
    /// backoff. Recovered detections are saved without delivering them again.
    pub(crate) fn persistent(config: QuotaAlertConfig, origin: AlertOrigin) -> Self {
        if !config.enabled {
            return Self::new(config);
        }
        let desktop = desktop::DesktopDelivery::start(&config).map(Arc::new);
        let webhooks = webhook::WebhookDelivery::start(&config).map(Arc::new);
        let mut monitor = match Self::with_storage(
            config.clone(),
            origin,
            Some(AppPaths::new().history_db_file()),
            None,
        ) {
            Ok(monitor) => monitor,
            Err(error) => {
                tracing::warn!("Cannot configure quota alert history: {error}");
                Self::new(config)
            }
        };
        monitor.desktop = desktop;
        monitor.webhooks = webhooks;
        monitor
    }

    /// Share the monitor's existing delivery workers. Both event families use
    /// the same endpoint queues, Retry-After deadlines and desktop coalescing.
    pub(crate) fn budget_delivery(&self) -> BudgetAlertDelivery {
        BudgetAlertDelivery {
            desktop: self.desktop.clone(),
            webhooks: self.webhooks.clone(),
            quiet_hours: self.config.quiet_hours.clone(),
            deferred: Arc::new(Mutex::new(schedule::DeferredBudgets::default())),
        }
    }

    #[cfg(test)]
    fn with_history(
        config: QuotaAlertConfig,
        origin: AlertOrigin,
        history: HistoryStore,
    ) -> Result<Self> {
        Self::with_storage(config, origin, None, Some(history))
    }

    fn with_storage(
        config: QuotaAlertConfig,
        origin: AlertOrigin,
        path: Option<PathBuf>,
        history: Option<HistoryStore>,
    ) -> Result<Self> {
        config.validate()?;
        // Delivery settings must never reset a cooldown. Empty channels and
        // default quiet hours serialize exactly like the original detector policy.
        let policy = QuotaAlertConfig {
            channels: NotificationChannels::default(),
            quiet_hours: QuietHoursConfig::default(),
            ..config.clone()
        };
        let config_key = hex::encode(Sha256::digest(serde_json::to_vec(&policy)?));
        Ok(Self {
            config,
            states: BTreeMap::new(),
            desktop: None,
            webhooks: None,
            deferred: schedule::DeferredQuotas::new(),
            persistence: Some(AlertPersistence {
                history,
                path,
                config_key,
                origin,
                retry_at: None,
                retry_delay: HISTORY_RETRY_MIN,
                pending: VecDeque::new(),
                pending_bytes: 0,
                dropped: 0,
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn observe(
        &mut self,
        payloads: &[ProviderPayload],
        now: DateTime<Utc>,
    ) -> Vec<QuotaAlert> {
        self.observe_guarded(payloads, now, || true)
    }

    fn observe_guarded(
        &mut self,
        payloads: &[ProviderPayload],
        now: DateTime<Utc>,
        still_running: impl Fn() -> bool,
    ) -> Vec<QuotaAlert> {
        let alerts = self.detect(payloads, now);
        // Detection may have waited for SQLite. A closed view must not start
        // desktop or webhook delivery when that outstanding operation returns.
        if still_running() && (self.desktop.is_some() || self.webhooks.is_some()) {
            for delivery in self.deferred.select(&alerts, payloads, &self.config, now) {
                if !still_running() {
                    break;
                }
                let alert = std::slice::from_ref(&delivery.alert);
                if let Some(desktop) = &self.desktop {
                    desktop.submit(alert, &self.config, delivery.deferred_at());
                }
                if let Some(webhooks) = &self.webhooks {
                    webhooks.submit(
                        alert,
                        &self.config,
                        delivery.detected_at,
                        delivery.deferred_at().is_some(),
                    );
                }
            }
        }
        alerts
    }

    fn detect(&mut self, payloads: &[ProviderPayload], now: DateTime<Utc>) -> Vec<QuotaAlert> {
        let Some(mut persistence) = self.persistence.take() else {
            return self.observe_in_memory(payloads, now);
        };
        if persistence
            .retry_at
            .is_some_and(|retry| Instant::now() < retry)
        {
            let alerts = self.observe_in_memory(payloads, now);
            persistence.retain(&alerts, now);
            self.persistence = Some(persistence);
            return alerts;
        }
        let mut attempted = None;
        let result = (|| {
            if persistence.history.is_none() {
                let path = persistence.path.as_deref().ok_or_else(|| {
                    CautError::Config("Quota alert history path is unavailable".into())
                })?;
                persistence.history = Some(HistoryStore::open(path)?);
            }
            let history = persistence.history.as_ref().ok_or_else(|| {
                CautError::Config("Quota alert history connection is unavailable".into())
            })?;
            history.alert_history().observe(
                &persistence.config_key,
                persistence.origin,
                now,
                persistence.pending.make_contiguous(),
                |checkpoint| {
                    if let Some(checkpoint) = checkpoint {
                        self.merge_checkpoint(checkpoint)?;
                    }
                    let alerts = self.observe_in_memory(payloads, now);
                    attempted = Some(alerts.clone());
                    Ok((self.checkpoint(), alerts))
                },
            )
        })();
        match result {
            Ok(alerts) => {
                persistence.recovered();
                self.persistence = Some(persistence);
                alerts
            }
            Err(error) => {
                let alerts = attempted.unwrap_or_else(|| self.observe_in_memory(payloads, now));
                persistence.retain(&alerts, now);
                let delay = persistence.retry_later();
                tracing::warn!(
                    retry_after_seconds = delay.as_secs(),
                    "Cannot save quota alerts; continuing in memory and retrying history: {error}"
                );
                self.persistence = Some(persistence);
                alerts
            }
        }
    }

    fn checkpoint(&self) -> QuotaAlertCheckpoint {
        QuotaAlertCheckpoint {
            version: 1,
            signal_observations: true,
            states: self
                .states
                .iter()
                .map(|(key, state)| (key.clone(), state.clone()))
                .collect(),
        }
    }

    #[cfg(test)]
    fn restore(&mut self, checkpoint: QuotaAlertCheckpoint) -> Result<()> {
        self.states = self.validate_checkpoint(checkpoint)?;
        Ok(())
    }

    fn merge_checkpoint(&mut self, checkpoint: QuotaAlertCheckpoint) -> Result<()> {
        // A transient failure must not let an older stored checkpoint erase
        // cooldowns already advanced by live delivery. Conversely, another
        // monitor may have observed recovery or a reset while we were offline.
        for (key, mut saved) in self.validate_checkpoint(checkpoint)? {
            let Some(current) = self.states.get_mut(&key) else {
                self.states.insert(key, saved);
                continue;
            };
            if (saved.observed_at, saved.last_seen) > (current.observed_at, current.last_seen) {
                std::mem::swap(current, &mut saved);
            }
            if let Some(boundary) = saved.reset.filter(|previous| {
                current.reset.is_some_and(|next| *previous != next)
                    && *previous <= current.observed_at
            }) {
                // Live polling may have learned the new reset while storage
                // was unavailable, without knowing the previous boundary.
                current.threshold.discard_before(boundary);
                current.forecast.discard_before(boundary);
                continue;
            }
            // A corrected future reset is the same window; missing metadata
            // must not erase the boundary needed to recognize the next reset.
            current.reset = current.reset.or(saved.reset);
            current.last_seen = current.last_seen.max(saved.last_seen);
            current.threshold.merge(saved.threshold);
            current.forecast.merge(saved.forecast);
        }
        Ok(())
    }

    fn validate_checkpoint(
        &self,
        checkpoint: QuotaAlertCheckpoint,
    ) -> Result<BTreeMap<(String, String), QuotaState>> {
        if checkpoint.version != 1 {
            return Err(CautError::Config(
                "Unsupported quota alert checkpoint version".into(),
            ));
        }
        let mut restored = BTreeMap::new();
        for (key, mut state) in checkpoint.states {
            if !checkpoint.signal_observations {
                // Older checkpoints only recorded the whole quota's time.
                // Normalize once; new empty forecasts retain their explicit
                // lack of evidence and cannot replace a measured recovery.
                state.threshold.observed_at.get_or_insert(state.observed_at);
                state.forecast.observed_at.get_or_insert(state.observed_at);
            }
            for signal in [&mut state.threshold, &mut state.forecast] {
                if let Some(sent) = signal.last_sent {
                    // Older checkpoints cannot identify the exact delivered
                    // observation; retain the strongest time bound they saved.
                    signal.last_sent_observed_at.get_or_insert_with(|| {
                        signal
                            .observed_at
                            .map_or(sent, |observed| observed.min(sent))
                    });
                }
            }
            if state
                .threshold
                .level
                .is_some_and(|level| level >= self.config.thresholds_percent.len())
                || state.forecast.level.is_some_and(|level| level >= 3)
                || state.observed_at > state.last_seen
                || state
                    .threshold
                    .last_sent
                    .is_some_and(|sent| sent > state.last_seen)
                || state
                    .forecast
                    .last_sent
                    .is_some_and(|sent| sent > state.last_seen)
                || [&state.threshold, &state.forecast]
                    .into_iter()
                    .any(|signal| {
                        signal.observed_at.map_or_else(
                            || signal.level.is_some() || signal.last_sent.is_some(),
                            |observed| observed > state.observed_at,
                        ) || signal.last_sent_observed_at.is_some_and(|observed| {
                            signal.last_sent.is_none_or(|sent| observed > sent)
                                || signal.observed_at.is_none_or(|latest| observed > latest)
                        })
                    })
                || restored.insert(key, state).is_some()
            {
                return Err(CautError::Config(
                    "Invalid quota alert checkpoint state".into(),
                ));
            }
        }
        Ok(restored)
    }

    fn observe_in_memory(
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
            let account_key = alert_account_key(payload);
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
                if state
                    .threshold
                    .notify(level, reading.observed_at, now, cooldown)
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
                    reading.observed_at,
                    now,
                    cooldown,
                ) {
                    conditions.push(condition);
                }
                for condition in conditions {
                    alerts.push(QuotaAlert {
                        provider: payload.provider.clone(),
                        source: payload.source.clone(),
                        account: payload
                            .account
                            .clone()
                            .or_else(|| identity.and_then(|value| value.account_email.clone())),
                        quota: reading.label.clone(),
                        observed_at: reading.observed_at,
                        used_percent: reading.percent,
                        resets_at: reading.reset,
                        condition,
                        scope_key: serde_json::json!([account_key, reading.key]).to_string(),
                    });
                }
            }
        }
        alerts
    }
}

fn alert_account_key(payload: &ProviderPayload) -> String {
    let identity = payload.usage.identity.as_ref();
    let email = identity.and_then(|value| value.account_email.as_deref());
    let organization = identity.and_then(|value| value.account_organization.as_deref());
    // Saved IDs distinguish imported duplicate labels and remain stable when
    // credentials refresh. Never use a credential fingerprint for this case.
    if let Some(id) = payload
        .selected_account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return serde_json::json!([
            payload.provider,
            payload.source,
            ["selected_account_id", id],
            email,
            organization,
        ])
        .to_string();
    }
    // Keep established identity keys unchanged when no saved ID was selected.
    let account_identity = serde_json::json!([
        payload.provider,
        payload.source,
        payload.account,
        email,
        organization,
    ]);
    payload.anonymous_observation_scope().map_or_else(
        || account_identity.to_string(),
        |scope| serde_json::json!([account_identity, ["observation_scope", scope]]).to_string(),
    )
}

fn forecast_condition(
    config: &ForecastAlertConfig,
    signal: &mut Signal,
    prediction: Option<UsageForecast>,
    observed_at: DateTime<Utc>,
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
    if signal.notify(level, observed_at, now, cooldown)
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
    for (label, window, estimate) in [
        (
            "primary",
            &payload.usage.primary,
            forecast.and_then(|value| value.primary_forecast),
        ),
        (
            "secondary",
            &payload.usage.secondary,
            forecast.and_then(|value| value.secondary_forecast),
        ),
        (
            "tertiary",
            &payload.usage.tertiary,
            forecast.and_then(|value| value.tertiary_forecast),
        ),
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
                forecast: estimate,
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
    if let Some(budget) = provider_budget_reading(payload, forecast) {
        readings.push(budget);
    }
    readings
}

fn provider_budget_reading(
    payload: &ProviderPayload,
    forecast: Option<&super::prediction::UsageForecasts>,
) -> Option<Reading> {
    let budget = payload.usage.provider_cost.as_ref()?;
    if !budget.limit.is_finite()
        || budget.limit <= 0.0
        || !budget.used.is_finite()
        || budget.used < 0.0
    {
        return None;
    }
    Some(Reading {
        key: serde_json::json!(["budget", budget.currency_code, budget.period, budget.limit])
            .to_string(),
        label: format!(
            "{} {} budget",
            budget.period.as_deref().unwrap_or("current"),
            budget.currency_code
        ),
        percent: budget.used_percent()?,
        reset: budget.resets_at,
        observed_at: budget.updated_at,
        forecast: forecast
            .and_then(|value| value.provider_cost_forecast.as_ref())
            .filter(|value| {
                value.budget == *budget && value.reason.is_none() && value.sample_count >= 3
            })
            .map(|value| value.forecast),
    })
}

fn mirrors_scoped_window(payload: &ProviderPayload, slot: &str, window: &RateWindow) -> bool {
    payload.usage.scoped.iter().any(|scope| {
        if !scope
            .window
            .used_percent
            .total_cmp(&window.used_percent)
            .is_eq()
            || scope.window.window_minutes != window.window_minutes
            || scope.window.resets_at != window.resets_at
        {
            return false;
        }
        // These providers deliberately copy named quotas into summary slots.
        // Equal values from unrelated providers or categories remain separate.
        match payload.provider.as_str() {
            "claude" => {
                // The Claude parser preserves each legacy Opus/Sonnet field
                // as its own named scope before choosing the summary slot.
                slot == "tertiary"
                    && scope.kind.as_deref() == Some("weekly_scoped")
                    && matches!(scope.label.to_ascii_lowercase().as_str(), "opus" | "sonnet")
            }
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
            "minimax" => crate::providers::minimax::is_summary_scope(scope, slot),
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
            observation_scope: None,
            selected_account_id: None,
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
                historical_range: None,
            }),
            secondary_forecast: None,
            tertiary_forecast: None,
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        }
    }

    #[test]
    fn ordinary_permission_is_independent_of_measured_thresholds_and_their_cooldowns() {
        let mut monitor = monitor();
        let mut current = payload(10.0, now());
        current.provider = "codex".into();
        current.usage.ordinary_usage_allowed = Some(false);
        assert!(
            monitor
                .observe(std::slice::from_ref(&current), now())
                .is_empty()
        );

        current.usage.primary.as_mut().unwrap().used_percent = 86.0;
        current.usage.updated_at += Duration::seconds(1);
        let seen = monitor.observe(std::slice::from_ref(&current), current.usage.updated_at);
        assert_eq!(seen.len(), 1);
        assert!(matches!(
            seen[0].condition,
            AlertCondition::Threshold { percent: 85 }
        ));
        assert_eq!(seen[0].used_percent, 86.0);

        current.usage.ordinary_usage_allowed = Some(true);
        current.usage.updated_at += Duration::seconds(1);
        assert!(
            monitor
                .observe(std::slice::from_ref(&current), current.usage.updated_at)
                .is_empty()
        );
    }

    #[test]
    fn saved_account_ids_separate_duplicate_labels_and_preserve_refresh_cooldowns() {
        let make = |id: &str, scope: &str, at| {
            let mut current = payload(90.0, at);
            current.provider = "factory".into();
            current.source = "api".into();
            current.selected_account_id = Some(id.into());
            current.observation_scope = Some(scope.into());
            current
        };
        let mut monitor = monitor();
        let first = monitor.observe(&[make("saved-a", "credential-a", now())], now());
        let second = monitor.observe(&[make("saved-b", "credential-b", now())], now());
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first[0].account.as_deref(), Some("work"));
        assert_eq!(second[0].account.as_deref(), Some("work"));
        assert_ne!(first[0].scope_key, second[0].scope_key);
        assert!(!serde_json::to_string(&first).unwrap().contains("saved-a"));

        let at = now() + Duration::seconds(1);
        let mut refreshed = make("saved-a", "rotated-credential-a", at);
        refreshed.account = Some("renamed-work".into());
        assert!(monitor.observe(&[refreshed], at).is_empty());
    }

    #[test]
    fn unidentified_credential_scopes_have_independent_persisted_cooldowns() {
        let make = |scope: &str, at| {
            let mut current = payload(90.0, at);
            current.provider = "factory".into();
            current.source = "api".into();
            current.account = None;
            current.observation_scope = Some(scope.into());
            current
        };
        let mut first = monitor();
        let alerts_a = first.observe(&[make("scope-a", now())], now());
        assert_eq!(alerts_a.len(), 1);
        assert!(
            !serde_json::to_string(&alerts_a)
                .unwrap()
                .contains("scope-a")
        );

        let checkpoint = serde_json::to_vec(&first.checkpoint()).unwrap();
        let mut restarted = monitor();
        restarted
            .restore(serde_json::from_slice(&checkpoint).unwrap())
            .unwrap();
        let at = now() + Duration::seconds(1);
        let alerts_b = restarted.observe(&[make("scope-b", at)], at);
        assert_eq!(alerts_b.len(), 1);
        assert_ne!(alerts_a[0].scope_key, alerts_b[0].scope_key);
        let at = now() + Duration::seconds(2);
        assert!(restarted.observe(&[make("scope-a", at)], at).is_empty());

        let at = now() + Duration::seconds(3);
        let mut known = make("scope-a", at);
        known.account = Some("known-account".into());
        assert_eq!(restarted.observe(std::slice::from_ref(&known), at).len(), 1);
        let at = now() + Duration::seconds(4);
        known.usage.updated_at = at;
        known.observation_scope = Some("rotated-scope".into());
        assert!(restarted.observe(&[known], at).is_empty());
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
            ("minimax", "MiniMax-M2.7 (interval)", "minimax_interval"),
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
    fn minimax_preserved_model_summaries_do_not_repeat_quota_alerts() {
        let mut current = payload(90.0, now());
        current.provider = "minimax".into();
        current.usage.secondary = Some(RateWindow::new(96.0));
        for (label, kind, window) in [
            (
                "general (interval)",
                "minimax_interval",
                current.usage.primary.clone().unwrap(),
            ),
            (
                "general (weekly)",
                "minimax_weekly",
                current.usage.secondary.clone().unwrap(),
            ),
            (
                "speech-2.8-hd (interval)",
                "minimax_interval",
                RateWindow::new(90.0),
            ),
        ] {
            current.usage.scoped.push(ScopedWindow {
                label: label.into(),
                kind: Some(kind.into()),
                severity: None,
                is_active: false,
                window,
            });
        }
        let alerts = monitor().observe(std::slice::from_ref(&current), now());
        assert_eq!(alerts.len(), 3);
        assert!(
            alerts
                .iter()
                .all(|alert| alert.quota != "primary" && alert.quota != "secondary")
        );

        // Equal speech/video allowances cannot identify a text-model summary.
        current
            .usage
            .scoped
            .retain(|scope| scope.label.starts_with("speech"));
        let alerts = monitor().observe(&[current], now());
        assert_eq!(alerts.len(), 3);
        assert!(alerts.iter().any(|alert| alert.quota == "primary"));
        assert!(alerts.iter().any(|alert| alert.quota == "secondary"));
    }

    #[test]
    fn claude_tertiary_mirrors_only_named_weekly_model_allowances() {
        for label in ["Opus", "Sonnet"] {
            let mut current = payload(5.0, now());
            let window = RateWindow {
                window_minutes: Some(10_080),
                resets_at: Some(now() + Duration::days(2)),
                ..RateWindow::new(90.0)
            };
            current.usage.tertiary = Some(window.clone());
            current.usage.scoped.push(ScopedWindow {
                label: label.into(),
                kind: Some("weekly_scoped".into()),
                severity: None,
                is_active: false,
                window,
            });
            let alerts = monitor().observe(std::slice::from_ref(&current), now());
            assert_eq!(alerts.len(), 1);
            assert_eq!(alerts[0].quota, format!("{label} (weekly_scoped)"));

            // A changing display countdown does not make a second allowance.
            current.usage.tertiary.as_mut().unwrap().reset_description = Some("in 2d".into());
            assert_eq!(
                monitor()
                    .observe(std::slice::from_ref(&current), now())
                    .len(),
                1
            );

            // Equal values in another provider's independent slot stay distinct.
            current.provider = "factory".into();
            assert_eq!(
                monitor()
                    .observe(std::slice::from_ref(&current), now())
                    .len(),
                2
            );
            current.provider = "claude".into();
            current.usage.scoped[0].kind = Some("session".into());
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

    fn measured_multi_window_payload() -> ProviderPayload {
        use crate::core::prediction::forecast_from_store;
        use crate::storage::SnapshotTrigger;

        let store = HistoryStore::open_in_memory().unwrap();
        let mut current = payload(5.0, now());
        current.provider = "factory".into();
        current.source = "api".into();
        for (minutes, secondary, tertiary) in [(20, 10.0, 10.0), (10, 30.0, 25.0), (0, 50.0, 40.0)]
        {
            current.usage.updated_at = now() - Duration::minutes(minutes);
            current.usage.secondary = Some(RateWindow {
                used_percent: secondary,
                window_minutes: Some(10_080),
                resets_at: Some(now() + Duration::days(2)),
                reset_description: None,
            });
            current.usage.tertiary = Some(RateWindow {
                used_percent: tertiary,
                window_minutes: Some(43_200),
                resets_at: Some(now() + Duration::hours(2)),
                reset_description: None,
            });
            store
                .record_fetch(&current, SnapshotTrigger::Periodic, Some("work-id"), None)
                .unwrap();
        }
        current.forecasts =
            forecast_from_store(&current, Some(&store), Some("token:work-id"), now());
        current
    }

    #[test]
    fn secondary_and_tertiary_alerts_use_their_own_history_and_cooldowns() {
        let current = measured_multi_window_payload();
        let mut alerts = monitor();
        let first = alerts.observe(std::slice::from_ref(&current), now());
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].quota, "secondary");
        assert!(matches!(
            first[0].condition,
            AlertCondition::Forecast {
                within_minutes: 30,
                ..
            }
        ));
        assert_eq!(first[1].quota, "tertiary");
        assert!(matches!(
            first[1].condition,
            AlertCondition::Forecast {
                within_minutes: 60,
                ..
            }
        ));
        assert!(
            alerts
                .observe(std::slice::from_ref(&current), now())
                .is_empty()
        );

        // Escalating one allowance must not re-send the other's warning.
        let at = now() + Duration::seconds(1);
        let mut escalated = current.clone();
        escalated.usage.updated_at = at;
        let forecasts = escalated.forecasts.as_mut().unwrap();
        forecasts.forecast_as_of = at;
        forecasts
            .secondary_forecast
            .as_mut()
            .unwrap()
            .time_to_limit_seconds = Some(5.0 * 60.0);
        let next = alerts.observe(&[escalated], at);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].quota, "secondary");
        assert!(matches!(
            next[0].condition,
            AlertCondition::Forecast {
                within_minutes: 10,
                ..
            }
        ));
    }

    #[test]
    fn secondary_and_tertiary_alerts_reject_unreliable_estimates() {
        let current = measured_multi_window_payload();
        for unavailable in ["cache", "pace", "history", "future"] {
            let mut invalid = current.clone();
            match unavailable {
                "cache" => {
                    invalid.cache = Some(UsageCacheInfo {
                        cached_at: now(),
                        age_seconds: 0,
                        stale: false,
                        reason: "fallback".into(),
                        fetch_error: Some("unavailable".into()),
                    });
                }
                "pace" => {
                    let forecasts = invalid.forecasts.as_mut().unwrap();
                    forecasts.secondary_forecast.as_mut().unwrap().method =
                        Some(ForecastMethod::WindowPace);
                    forecasts.tertiary_forecast.as_mut().unwrap().method =
                        Some(ForecastMethod::WindowPace);
                }
                "history" => {
                    invalid.forecasts.as_mut().unwrap().history_error =
                        Some("history unavailable".into());
                }
                "future" => {
                    invalid.forecasts.as_mut().unwrap().forecast_as_of =
                        now() + Duration::minutes(1);
                }
                _ => unreachable!(),
            }
            assert!(
                monitor().observe(&[invalid], now()).is_empty(),
                "{unavailable}"
            );
        }
        // The shared cache policy includes the TTL boundary and expires data
        // only after it. Check both sides without assuming a shorter alert TTL.
        let boundary = now() + Duration::seconds(i64::try_from(DEFAULT_OFFLINE_TTL_SECS).unwrap());
        assert_eq!(
            monitor()
                .observe(std::slice::from_ref(&current), boundary)
                .len(),
            2
        );
        assert!(
            monitor()
                .observe(&[current], boundary + Duration::seconds(1))
                .is_empty()
        );
    }

    #[test]
    fn secondary_depletion_alert_identifies_the_weekly_allowance() {
        let mut current = payload(5.0, now());
        current.usage.secondary = Some(RateWindow::new(60.0));
        let mut prediction = forecast(25.0 * 60.0, ForecastMethod::RecentHistory, now());
        prediction.secondary_forecast = prediction.primary_forecast.take();
        current.forecasts = Some(prediction);
        let alerts = monitor().observe(&[current], now());
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].quota, "secondary");
        assert!(matches!(
            alerts[0].condition,
            AlertCondition::Forecast {
                within_minutes: 30,
                ..
            }
        ));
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

    fn durable_monitor(
        path: &std::path::Path,
        origin: AlertOrigin,
        cooldown_seconds: u32,
    ) -> QuotaAlerts {
        QuotaAlerts::with_history(
            QuotaAlertConfig {
                enabled: true,
                cooldown_seconds,
                ..QuotaAlertConfig::default()
            },
            origin,
            HistoryStore::open(path).unwrap(),
        )
        .unwrap()
    }

    fn retry_history_now(monitor: &mut QuotaAlerts) {
        monitor.persistence.as_mut().unwrap().retry_at = Some(Instant::now());
    }

    #[test]
    fn changing_delivery_channels_preserves_existing_cooldowns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut first = durable_monitor(&path, AlertOrigin::Watch, 900);
        assert_eq!(first.observe(&[payload(85.0, now())], now()).len(), 1);
        let mut config = first.config.clone();
        drop(first);
        config.channels.desktop = true;
        config.channels.webhooks.push(WebhookConfig {
            url: "https://example.com/notifications".into(),
            ..WebhookConfig::default()
        });
        config.quiet_hours = QuietHoursConfig {
            enabled: true,
            start: "22:00".into(),
            end: "08:00".into(),
            timezone: "America/New_York".into(),
        };
        let mut second = QuotaAlerts::with_history(
            config,
            AlertOrigin::Daemon,
            HistoryStore::open(&path).unwrap(),
        )
        .unwrap();
        let later = now() + Duration::seconds(10);
        assert!(second.observe(&[payload(86.0, later)], later).is_empty());
        let escalation = later + Duration::seconds(1);
        assert_eq!(
            second
                .observe(&[payload(99.0, escalation)], escalation)
                .len(),
            1
        );
    }

    #[test]
    fn durable_alerts_survive_restart_and_keep_accounts_and_sources_separate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut first = durable_monitor(&path, AlertOrigin::Watch, 900);
        assert_eq!(first.observe(&[payload(90.0, now())], now()).len(), 1);
        drop(first);

        let mut restarted = durable_monitor(&path, AlertOrigin::Daemon, 900);
        let at = now() + Duration::seconds(1);
        assert!(restarted.observe(&[payload(90.0, at)], at).is_empty());
        let mut personal = payload(90.0, at);
        personal.account = Some("personal".into());
        assert_eq!(restarted.observe(&[personal], at).len(), 1);
        let mut other_source = payload(90.0, at);
        other_source.source = "web".into();
        assert_eq!(restarted.observe(&[other_source], at).len(), 1);

        let history = HistoryStore::open(&path).unwrap();
        let rows = history
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.last().unwrap().origin, AlertOrigin::Watch);
        assert_eq!(rows[0].alert.source, "web");
        assert_eq!(rows[1].alert.account.as_deref(), Some("personal"));
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains("scope_key"));
        assert!(!json.contains("scopeKey"));
        assert!(!json.contains("config_key"));
    }

    #[test]
    fn durable_recovery_and_reset_transitions_rearm_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut first = durable_monitor(&path, AlertOrigin::Watch, 86_400);
        assert_eq!(first.observe(&[payload(95.0, now())], now()).len(), 1);
        let at = now() + Duration::seconds(1);
        assert!(first.observe(&[payload(20.0, at)], at).is_empty());
        drop(first);

        let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 86_400);
        let at = now() + Duration::seconds(2);
        assert_eq!(restarted.observe(&[payload(95.0, at)], at).len(), 1);
        let at = at + Duration::seconds(1);
        let mut cached_recovery = payload(20.0, at);
        cached_recovery.cache = Some(UsageCacheInfo {
            cached_at: at,
            age_seconds: 0,
            stale: false,
            reason: "offline".into(),
            fetch_error: None,
        });
        assert!(restarted.observe(&[cached_recovery], at).is_empty());
        drop(restarted);

        let mut restarted = durable_monitor(&path, AlertOrigin::Daemon, 86_400);
        let at = now() + Duration::seconds(4);
        assert!(restarted.observe(&[payload(95.0, at)], at).is_empty());
        let at = now() + Duration::hours(5) + Duration::seconds(1);
        let mut next_period = payload(95.0, at);
        next_period.usage.primary.as_mut().unwrap().resets_at = Some(at + Duration::hours(5));
        assert_eq!(restarted.observe(&[next_period], at).len(), 1);
        assert_eq!(
            HistoryStore::open(&path)
                .unwrap()
                .alert_history()
                .list(&crate::storage::alerts::AlertFilter::default())
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn concurrent_monitors_claim_an_alert_under_the_same_write_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let monitors = [
            durable_monitor(&path, AlertOrigin::Watch, 900),
            durable_monitor(&path, AlertOrigin::Daemon, 900),
        ];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = monitors
            .into_iter()
            .map(|mut monitor| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    monitor.observe(&[payload(90.0, now())], now()).len()
                })
            })
            .collect();
        let delivered: usize = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .sum();
        assert_eq!(delivered, 1);
        assert_eq!(
            HistoryStore::open(&path)
                .unwrap()
                .alert_history()
                .list(&crate::storage::alerts::AlertFilter::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn failed_checkpoint_write_recovers_events_and_cooldowns_without_redelivery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut monitor = durable_monitor(&path, AlertOrigin::Watch, 900);
        let database = rusqlite::Connection::open(&path).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_alert_checkpoint BEFORE INSERT ON quota_alert_checkpoints
             BEGIN SELECT RAISE(ABORT, 'fixture checkpoint write failure'); END;",
            )
            .unwrap();
        // Insertion of the alert precedes the failing checkpoint write. Both
        // must roll back, while terminal monitoring still gets its first alert.
        assert_eq!(monitor.observe(&[payload(90.0, now())], now()).len(), 1);
        assert_eq!(monitor.persistence.as_ref().unwrap().pending.len(), 1);
        for table in ["quota_alert_events", "quota_alert_checkpoints"] {
            let count: i64 = database
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0);
        }
        let at = now() + Duration::seconds(1);
        assert!(monitor.observe(&[payload(90.0, at)], at).is_empty());
        let at = now() + Duration::seconds(2);
        assert!(monitor.observe(&[payload(20.0, at)], at).is_empty());
        let at = now() + Duration::seconds(3);
        assert_eq!(monitor.observe(&[payload(90.0, at)], at).len(), 1);
        assert_eq!(monitor.persistence.as_ref().unwrap().pending.len(), 2);

        database
            .execute_batch("DROP TRIGGER reject_alert_checkpoint")
            .unwrap();
        retry_history_now(&mut monitor);
        let recovered_at = now() + Duration::seconds(4);
        assert!(
            monitor
                .observe(&[payload(90.0, recovered_at)], recovered_at)
                .is_empty(),
            "recovery must save old detections without delivering them again"
        );
        assert!(monitor.persistence.as_ref().unwrap().pending.is_empty());
        let stored = HistoryStore::open(&path)
            .unwrap()
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].recorded_at, now() + Duration::seconds(3));
        assert_eq!(stored[1].recorded_at, now());
        drop(monitor);
        let mut restarted = durable_monitor(&path, AlertOrigin::Daemon, 900);
        let at = recovered_at + Duration::seconds(1);
        assert!(restarted.observe(&[payload(90.0, at)], at).is_empty());
        let at = at + Duration::seconds(1);
        assert_eq!(restarted.observe(&[payload(99.0, at)], at).len(), 1);
    }

    #[test]
    fn unavailable_history_at_start_recovers_with_original_detection_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        std::fs::create_dir(&path).unwrap();
        let mut monitor = QuotaAlerts::with_storage(
            QuotaAlertConfig {
                enabled: true,
                ..QuotaAlertConfig::default()
            },
            AlertOrigin::Watch,
            Some(path.clone()),
            None,
        )
        .unwrap();
        assert_eq!(monitor.observe(&[payload(90.0, now())], now()).len(), 1);
        let first_retry = monitor.persistence.as_ref().unwrap().retry_at;
        std::fs::rename(&path, directory.path().join("previously-blocked-path")).unwrap();
        let at = now() + Duration::seconds(1);
        assert!(monitor.observe(&[payload(90.0, at)], at).is_empty());
        assert!(
            !path.exists(),
            "backoff must avoid probing storage on every poll"
        );
        assert_eq!(monitor.persistence.as_ref().unwrap().retry_at, first_retry);

        retry_history_now(&mut monitor);
        let at = now() + Duration::seconds(2);
        assert!(monitor.observe(&[payload(90.0, at)], at).is_empty());
        let history = HistoryStore::open(&path).unwrap();
        let stored = history
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].recorded_at, now());
        assert_eq!(stored[0].alert.observed_at, now());
        assert_eq!(stored[0].origin, AlertOrigin::Watch);
        assert!(monitor.persistence.as_ref().unwrap().retry_at.is_none());
        drop(monitor);
        let mut restarted = durable_monitor(&path, AlertOrigin::Daemon, 900);
        let at = now() + Duration::seconds(3);
        assert!(restarted.observe(&[payload(90.0, at)], at).is_empty());
    }

    #[test]
    fn recovery_merges_other_monitors_without_losing_local_cooldowns_or_rearming_old_windows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut primary = durable_monitor(&path, AlertOrigin::Watch, 900);
        let mut peer = durable_monitor(&path, AlertOrigin::Daemon, 900);
        assert_eq!(primary.observe(&[payload(70.0, now())], now()).len(), 1);
        let database = rusqlite::Connection::open(&path).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_alert_checkpoint BEFORE INSERT ON quota_alert_checkpoints
                 BEGIN SELECT RAISE(ABORT, 'temporary checkpoint failure'); END;",
            )
            .unwrap();
        let failed_at = now() + Duration::seconds(1);
        assert_eq!(
            primary
                .observe(&[payload(90.0, failed_at)], failed_at)
                .len(),
            1
        );
        database
            .execute_batch("DROP TRIGGER reject_alert_checkpoint")
            .unwrap();

        // Another monitor claims a different account during the outage. Its
        // checkpoint is older for our first account but newer for the second.
        let peer_at = now() + Duration::seconds(2);
        let mut other = payload(90.0, peer_at);
        other.account = Some("another-account".into());
        assert_eq!(peer.observe(std::slice::from_ref(&other), peer_at).len(), 1);
        retry_history_now(&mut primary);
        let recovered_at = now() + Duration::seconds(3);
        other.usage.updated_at = recovered_at;
        assert!(
            primary
                .observe(&[payload(90.0, recovered_at), other], recovered_at)
                .is_empty()
        );
        assert_eq!(
            HistoryStore::open(&path)
                .unwrap()
                .alert_history()
                .list(&crate::storage::alerts::AlertFilter::default())
                .unwrap()
                .len(),
            3
        );

        // A later recovery observed by a peer must still rearm a real new
        // crossing; merging cannot preserve an obsolete warning level.
        let at = now() + Duration::seconds(4);
        assert!(peer.observe(&[payload(10.0, at)], at).is_empty());
        let at = now() + Duration::seconds(5);
        assert_eq!(primary.observe(&[payload(90.0, at)], at).len(), 1);
        drop(primary);
        let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 900);
        let at = now() + Duration::seconds(6);
        assert!(restarted.observe(&[payload(90.0, at)], at).is_empty());
    }

    #[test]
    fn recovery_preserves_delivered_cooldowns_when_a_peer_corrects_a_future_reset() {
        for corrected_reset in [
            Some(now() + Duration::hours(5) + Duration::seconds(1)),
            None,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("history.sqlite");
            let mut primary = durable_monitor(&path, AlertOrigin::Watch, 900);
            let mut peer = durable_monitor(&path, AlertOrigin::Daemon, 900);
            assert_eq!(primary.observe(&[payload(90.0, now())], now()).len(), 1);
            let database = rusqlite::Connection::open(&path).unwrap();
            database
                .execute_batch(
                    "CREATE TRIGGER reject_alert_checkpoint BEFORE INSERT ON quota_alert_checkpoints
                     BEGIN SELECT RAISE(ABORT, 'temporary checkpoint failure'); END;",
                )
                .unwrap();
            let at = now() + Duration::seconds(600);
            assert!(primary.observe(&[payload(10.0, at)], at).is_empty());
            let delivered_at = now() + Duration::seconds(700);
            assert_eq!(
                primary
                    .observe(&[payload(90.0, delivered_at)], delivered_at)
                    .len(),
                1
            );
            database
                .execute_batch("DROP TRIGGER reject_alert_checkpoint")
                .unwrap();

            let at = now() + Duration::seconds(710);
            let mut observed = payload(90.0, at);
            observed.usage.primary.as_mut().unwrap().resets_at = corrected_reset;
            assert!(peer.observe(std::slice::from_ref(&observed), at).is_empty());
            retry_history_now(&mut primary);
            let at = now() + Duration::seconds(901);
            observed.usage.updated_at = at;
            assert!(
                primary
                    .observe(std::slice::from_ref(&observed), at)
                    .is_empty(),
                "a changed future reset must not erase the warning delivered during the outage"
            );
            let state = primary.states.values().next().unwrap();
            assert_eq!(state.threshold.last_sent, Some(delivered_at));
            assert_eq!(
                state.reset,
                corrected_reset.or_else(|| Some(now() + Duration::hours(5)))
            );
            drop(primary);

            let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 900);
            observed.usage.updated_at += Duration::seconds(1);
            assert!(
                restarted
                    .observe(std::slice::from_ref(&observed), observed.usage.updated_at)
                    .is_empty()
            );
            observed.usage.updated_at = delivered_at + Duration::seconds(900);
            assert_eq!(
                restarted
                    .observe(std::slice::from_ref(&observed), observed.usage.updated_at)
                    .len(),
                1
            );
            assert_eq!(
                HistoryStore::open(&path)
                    .unwrap()
                    .alert_history()
                    .list(&crate::storage::alerts::AlertFilter::default())
                    .unwrap()
                    .len(),
                3
            );
        }
    }

    #[test]
    fn recovery_restores_a_known_boundary_when_live_reset_metadata_was_missing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let preserved = directory.path().join("preserved.sqlite");
        let mut first = durable_monitor(&path, AlertOrigin::Daemon, 86_400);
        assert_eq!(first.observe(&[payload(90.0, now())], now()).len(), 1);
        drop(first);
        std::fs::rename(&path, &preserved).unwrap();
        std::fs::create_dir(&path).unwrap();

        let mut live = QuotaAlerts::with_storage(
            QuotaAlertConfig {
                enabled: true,
                cooldown_seconds: 86_400,
                ..QuotaAlertConfig::default()
            },
            AlertOrigin::Watch,
            Some(path.clone()),
            None,
        )
        .unwrap();
        let at = now() + Duration::seconds(600);
        let mut unknown_reset = payload(90.0, at);
        unknown_reset.usage.primary.as_mut().unwrap().resets_at = None;
        assert_eq!(
            live.observe(std::slice::from_ref(&unknown_reset), at).len(),
            1
        );
        std::fs::rename(&path, directory.path().join("previously-blocked-path")).unwrap();
        std::fs::rename(preserved, &path).unwrap();
        retry_history_now(&mut live);
        unknown_reset.usage.updated_at += Duration::seconds(1);
        assert!(
            live.observe(
                std::slice::from_ref(&unknown_reset),
                unknown_reset.usage.updated_at
            )
            .is_empty()
        );
        assert_eq!(
            live.states.values().next().unwrap().reset,
            Some(now() + Duration::hours(5))
        );
        drop(live);

        let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 86_400);
        let at = now() + Duration::hours(5) + Duration::seconds(1);
        let mut next_period = payload(90.0, at);
        next_period.usage.primary.as_mut().unwrap().resets_at = Some(at + Duration::hours(5));
        assert_eq!(
            restarted.observe(&[next_period], at).len(),
            1,
            "the restored boundary must rearm a real reset before the one-day cooldown expires"
        );
        assert_eq!(
            HistoryStore::open(&path)
                .unwrap()
                .alert_history()
                .list(&crate::storage::alerts::AlertFilter::default())
                .unwrap()
                .len(),
            3
        );
    }

    #[derive(Clone, Copy)]
    enum ElapsedBoundaryEvidence {
        MissingForecast,
        Escalation,
        Recovery,
    }

    fn assert_reconciled_elapsed_boundary(
        state: &QuotaState,
        evidence: ElapsedBoundaryEvidence,
        at: DateTime<Utc>,
    ) {
        let escalated = matches!(evidence, ElapsedBoundaryEvidence::Escalation);
        for signal in [&state.threshold, &state.forecast] {
            assert_eq!(signal.last_sent, escalated.then_some(at));
            assert_eq!(signal.last_sent_observed_at, escalated.then_some(at));
            if matches!(evidence, ElapsedBoundaryEvidence::Recovery) {
                assert!(signal.level.is_none());
                assert_eq!(signal.observed_at, Some(at));
            }
        }
        if matches!(evidence, ElapsedBoundaryEvidence::MissingForecast) {
            assert!(state.forecast.observed_at.is_none());
        }
    }

    #[test]
    fn recovery_reconciles_deliveries_and_measured_evidence_across_an_elapsed_boundary() {
        for (delayed, evidence) in [
            (false, ElapsedBoundaryEvidence::MissingForecast),
            (true, ElapsedBoundaryEvidence::MissingForecast),
            (true, ElapsedBoundaryEvidence::Escalation),
            (true, ElapsedBoundaryEvidence::Recovery),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("history.sqlite");
            let preserved = directory.path().join("preserved.sqlite");
            let mut first = durable_monitor(&path, AlertOrigin::Daemon, 86_400);
            assert_eq!(first.observe(&[payload(90.0, now())], now()).len(), 1);
            drop(first);
            std::fs::rename(&path, &preserved).unwrap();
            std::fs::create_dir(&path).unwrap();

            let mut live = QuotaAlerts::with_storage(
                QuotaAlertConfig {
                    enabled: true,
                    cooldown_seconds: 86_400,
                    ..QuotaAlertConfig::default()
                },
                AlertOrigin::Watch,
                Some(path.clone()),
                None,
            )
            .unwrap();
            let boundary = now() + Duration::hours(5);
            let old_at = boundary - Duration::seconds(1);
            let delivered_at = if delayed {
                boundary + Duration::seconds(1)
            } else {
                old_at
            };
            let mut old = payload(90.0, old_at);
            old.usage.primary.as_mut().unwrap().resets_at = None;
            old.forecasts = Some(forecast(45.0 * 60.0, ForecastMethod::RecentHistory, old_at));
            assert_eq!(live.observe(&[old], delivered_at).len(), 2);

            // Before storage recovers, the next reading learns the new reset
            // without knowing the previous boundary. Its quota timestamp alone
            // cannot identify which period produced the earlier deliveries.
            let current_at = boundary + Duration::seconds(2);
            let escalated = matches!(evidence, ElapsedBoundaryEvidence::Escalation);
            let mut current = payload(if escalated { 99.0 } else { 90.0 }, current_at);
            current.usage.primary.as_mut().unwrap().resets_at = Some(boundary + Duration::hours(5));
            if !matches!(evidence, ElapsedBoundaryEvidence::MissingForecast) {
                let mut prediction =
                    forecast(5.0 * 60.0, ForecastMethod::RecentHistory, current_at);
                if matches!(evidence, ElapsedBoundaryEvidence::Recovery) {
                    current.usage.primary.as_mut().unwrap().used_percent = 10.0;
                    let primary = prediction.primary_forecast.as_mut().unwrap();
                    primary.status = ForecastStatus::Sustainable;
                    primary.time_to_limit_seconds = None;
                    primary.will_last_to_reset = Some(true);
                }
                current.forecasts = Some(prediction);
            }
            assert_eq!(
                live.observe(std::slice::from_ref(&current), current_at)
                    .len(),
                if escalated { 2 } else { 0 }
            );

            std::fs::rename(&path, directory.path().join("previously-blocked-path")).unwrap();
            std::fs::rename(preserved, &path).unwrap();
            retry_history_now(&mut live);
            let recovered_at = current_at + Duration::seconds(1);
            assert!(live.observe(&[], recovered_at).is_empty());
            assert_reconciled_elapsed_boundary(
                live.states.values().next().unwrap(),
                evidence,
                current_at,
            );
            drop(live);

            // Both the reconciled checkpoint and the backfilled detections
            // survive restart, without delivering old detections again.
            let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 86_400);
            current.usage.updated_at = recovered_at;
            current.usage.primary.as_mut().unwrap().used_percent =
                if escalated { 99.0 } else { 90.0 };
            current.forecasts = Some(forecast(
                if escalated { 5.0 } else { 45.0 } * 60.0,
                ForecastMethod::RecentHistory,
                recovered_at,
            ));
            assert_eq!(
                restarted.observe(&[current], recovered_at).len(),
                if escalated { 0 } else { 2 }
            );
            assert_eq!(
                HistoryStore::open(&path)
                    .unwrap()
                    .alert_history()
                    .list(&crate::storage::alerts::AlertFilter::default())
                    .unwrap()
                    .len(),
                5
            );
        }
    }

    #[test]
    fn recovery_merges_measured_forecast_evidence_independently_of_newer_quota_readings() {
        let measured = |at, sustainable| {
            let mut reading = payload(50.0, at);
            let mut prediction = forecast(45.0 * 60.0, ForecastMethod::RecentHistory, at);
            if sustainable {
                let primary = prediction.primary_forecast.as_mut().unwrap();
                primary.status = ForecastStatus::Sustainable;
                primary.time_to_limit_seconds = None;
                primary.will_last_to_reset = Some(true);
            }
            reading.forecasts = Some(prediction);
            reading
        };
        let missing_history = |at| {
            let mut reading = measured(at, false);
            reading.forecasts.as_mut().unwrap().history_error = Some("history unavailable".into());
            reading
        };
        for peer_recovers in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("history.sqlite");
            let mut primary = durable_monitor(&path, AlertOrigin::Watch, 900);
            let mut peer = durable_monitor(&path, AlertOrigin::Daemon, 900);
            assert_eq!(primary.observe(&[measured(now(), false)], now()).len(), 1);
            let database = rusqlite::Connection::open(&path).unwrap();
            database.execute_batch(
                "CREATE TRIGGER reject_alert_checkpoint BEFORE INSERT ON quota_alert_checkpoints
                 BEGIN SELECT RAISE(ABORT, 'temporary checkpoint failure'); END;",
            ).unwrap();
            let at = now() + Duration::seconds(1);
            let observation = if peer_recovers {
                missing_history(at)
            } else {
                measured(at, true)
            };
            assert!(primary.observe(&[observation], at).is_empty());
            database
                .execute_batch("DROP TRIGGER reject_alert_checkpoint")
                .unwrap();

            let at = now() + Duration::seconds(2);
            let observation = if peer_recovers {
                measured(at, true)
            } else {
                missing_history(at)
            };
            assert!(peer.observe(&[observation], at).is_empty());
            if peer_recovers {
                // Local quota progress during backoff must not make an old
                // forecast look newer than the peer's measured recovery.
                let at = now() + Duration::seconds(3);
                assert!(primary.observe(&[missing_history(at)], at).is_empty());
            }
            retry_history_now(&mut primary);
            let at = now() + Duration::seconds(4);
            let alerts = primary.observe(&[measured(at, false)], at);
            assert_eq!(
                alerts.len(),
                1,
                "measured recovery must rearm the next forecast crossing"
            );
            assert!(matches!(
                alerts[0].condition,
                AlertCondition::Forecast {
                    within_minutes: 60,
                    ..
                }
            ));
            drop(primary);
            let mut restarted = durable_monitor(&path, AlertOrigin::Watch, 900);
            let at = now() + Duration::seconds(5);
            assert!(restarted.observe(&[measured(at, false)], at).is_empty());
            assert_eq!(
                HistoryStore::open(&path)
                    .unwrap()
                    .alert_history()
                    .list(&crate::storage::alerts::AlertFilter::default())
                    .unwrap()
                    .len(),
                2
            );
        }
    }

    #[test]
    fn legacy_checkpoints_keep_cooldowns_without_treating_new_missing_forecasts_as_evidence() {
        let mut first = monitor();
        assert_eq!(first.observe(&[payload(90.0, now())], now()).len(), 1);
        let mut legacy = serde_json::to_value(first.checkpoint()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("signal_observations");
        for entry in legacy["states"].as_array_mut().unwrap() {
            for name in ["threshold", "forecast"] {
                let signal = entry[1][name].as_object_mut().unwrap();
                signal.remove("observed_at");
                signal.remove("last_sent_observed_at");
            }
        }
        let mut restarted = monitor();
        restarted
            .merge_checkpoint(serde_json::from_value(legacy).unwrap())
            .unwrap();
        let at = now() + Duration::seconds(1);
        assert!(restarted.observe(&[payload(90.0, at)], at).is_empty());
        assert_eq!(
            restarted
                .states
                .values()
                .next()
                .unwrap()
                .threshold
                .last_sent,
            Some(now())
        );
        let checkpoint = restarted.checkpoint();
        assert!(checkpoint.signal_observations);
        assert_eq!(checkpoint.states[0].1.forecast.observed_at, Some(now()));

        let fresh = first.checkpoint();
        assert!(fresh.signal_observations);
        assert!(fresh.states[0].1.forecast.observed_at.is_none());
        let mut unknown = monitor();
        unknown.merge_checkpoint(fresh).unwrap();
        assert!(
            unknown
                .states
                .values()
                .next()
                .unwrap()
                .forecast
                .observed_at
                .is_none()
        );
    }

    #[test]
    fn outage_backlog_is_bounded_and_recovery_keeps_the_newest_detected_events() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        std::fs::create_dir(&path).unwrap();
        let mut monitor = QuotaAlerts::with_storage(
            QuotaAlertConfig {
                enabled: true,
                ..QuotaAlertConfig::default()
            },
            AlertOrigin::Watch,
            Some(path.clone()),
            None,
        )
        .unwrap();
        let observations: Vec<_> = (0..MAX_PENDING_ALERTS + 3)
            .map(|index| {
                let mut reading = payload(90.0, now());
                reading.account = Some(format!("account-{index}"));
                reading
            })
            .collect();
        assert_eq!(
            monitor.observe(&observations, now()).len(),
            observations.len()
        );
        let persistence = monitor.persistence.as_ref().unwrap();
        assert!(persistence.pending.len() <= MAX_PENDING_ALERTS);
        assert!(persistence.pending_bytes <= MAX_PENDING_ALERT_BYTES);
        assert!(persistence.dropped >= 3);
        assert_eq!(
            persistence.pending.back().unwrap().alert.account,
            observations.last().unwrap().account
        );
        let retained = persistence.pending.len();
        std::fs::rename(&path, directory.path().join("previously-blocked-path")).unwrap();
        retry_history_now(&mut monitor);
        assert!(monitor.observe(&observations, now()).is_empty());
        let stored = HistoryStore::open(&path)
            .unwrap()
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(stored.len(), retained);
        assert_eq!(
            stored[0].alert.account,
            observations.last().unwrap().account
        );
        assert!(monitor.persistence.as_ref().unwrap().pending.is_empty());
        assert_eq!(monitor.persistence.as_ref().unwrap().pending_bytes, 0);
    }
}
