//! Prediction utilities for usage trends.
//!
//! Provides velocity calculations over recent history snapshots. Velocity is
//! measured as percentage points per hour.

use std::borrow::Cow;
use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::core::models::{
    ProviderCostSnapshot, ProviderPayload, RateWindow, ScopedWindow, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::{HistoryStore, StoredSnapshot, StoredUsageSnapshot};

/// Bound document decoding for additional-window and spending-cap forecasts.
pub(crate) const MAX_ADDITIONAL_HISTORY_SAMPLES: usize = 512;
const FORECAST_LOOKBACK_HOURS: i64 = 6;

/// Forecasts for one fresh provider observation, shared by CLI and MCP output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageForecasts {
    /// Provider observation time used by the ordinary quota forecasts.
    /// Reading the same observation later never renews its evidence.
    pub forecast_as_of: DateTime<Utc>,
    pub primary_forecast: Option<UsageForecast>,
    /// Independent account-wide secondary limit, when the provider exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_forecast: Option<UsageForecast>,
    /// Independent tertiary limit with a stable meaning across observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tertiary_forecast: Option<UsageForecast>,
    pub scoped_forecasts: Vec<ScopedQuotaForecast>,
    pub provider_cost_forecast: Option<ProviderCostForecast>,
    /// A history failure must remain visible even if window pace is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_error: Option<String>,
}

/// Load only the selected account's history and forecast a fresh observation.
///
/// `account_key` is an optional exact registry ID or stable key (for example
/// `token:<token-account-id>`). Without it, the payload's label is resolved
/// conservatively: ambiguous labels report an error and never combine accounts.
/// Cached observations never produce forecasts, nor cause history reads.
#[must_use]
pub fn forecast_from_store(
    payload: &ProviderPayload,
    store: Option<&HistoryStore>,
    account_key: Option<&str>,
    now: DateTime<Utc>,
) -> Option<UsageForecasts> {
    if payload.cache.is_some() || payload.provider == "vertexai" || !payload.usage.has_quota() {
        return None;
    }
    let mut history_error = None;
    let observed_key = crate::storage::history::observed_account_key(payload, None);
    let account = account_key
        .or(payload.account.as_deref())
        .filter(|account| !account.trim().is_empty())
        .or(observed_key.as_deref());
    let as_of = payload.usage.updated_at;
    let snapshots = account.filter(|_| as_of <= now).and_then(|account| {
        let store = store?;
        let provider = Provider::from_cli_name(&payload.provider).ok()?;
        match store.get_snapshots_for_account(
            &provider,
            Some(account),
            as_of - Duration::hours(FORECAST_LOOKBACK_HOURS),
            as_of,
        ) {
            Ok(snapshots) => Some(snapshots),
            Err(error) => {
                tracing::warn!(%error, "Could not load account history for forecast");
                history_error = Some(error.to_string());
                None
            }
        }
    });
    let usage_history = if let (Some(store), Some(snapshots)) = (store, snapshots.as_deref()) {
        match load_usage_history(snapshots, |id| store.get_usage_snapshot(id)) {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(%error, "Could not load complete forecast observations");
                history_error = Some(error.to_string());
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let mut forecast = forecast_payload(payload, snapshots.as_deref(), &usage_history, now)?;
    forecast.history_error = history_error;
    Some(forecast)
}

/// Decode the latest bounded set of already account-selected documents.
pub(crate) fn load_usage_history(
    snapshots: &[StoredSnapshot],
    mut read: impl FnMut(i64) -> Result<Option<StoredUsageSnapshot>>,
) -> Result<Vec<UsageHistorySample>> {
    let mut recent: Vec<_> = snapshots.iter().collect();
    recent.sort_by_key(|snapshot| (snapshot.fetched_at, snapshot.id));
    recent
        .into_iter()
        .rev()
        .take(MAX_ADDITIONAL_HISTORY_SAMPLES)
        .map(|record| {
            let usage = read(record.id)?.ok_or_else(|| {
                CautError::Config(format!(
                    "History observation {} disappeared while loading forecast",
                    record.id,
                ))
            })?;
            Ok(UsageHistorySample {
                record: record.clone(),
                usage,
            })
        })
        .collect()
}

/// Forecast each quota from its own account-selected observations.
#[must_use]
pub fn forecast_payload(
    payload: &ProviderPayload,
    history: Option<&[StoredSnapshot]>,
    usage_history: &[UsageHistorySample],
    now: DateTime<Utc>,
) -> Option<UsageForecasts> {
    if payload.cache.is_some() || payload.provider == "vertexai" || !payload.usage.has_quota() {
        return None;
    }
    let lookback = Duration::hours(FORECAST_LOOKBACK_HOURS);
    let as_of = payload.usage.updated_at;
    let history = history.unwrap_or_default();
    // Persistence can fail while existing history remains readable. Verify the
    // current observation's metadata before synthesizing an endpoint from an
    // old row. Keep only the suffix after the last mismatch: filtering individual
    // rows would reconnect an earlier A segment across an intervening B meter.
    let boundary = history
        .iter()
        .chain(usage_history.iter().map(|sample| &sample.record))
        .filter(|point| point.fetched_at <= as_of && !same_payload_meter(payload, point))
        .map(|point| (point.fetched_at, point.id))
        .max();
    let history = boundary.map_or_else(
        || Cow::Borrowed(history),
        |boundary| {
            Cow::Owned(
                history
                    .iter()
                    .filter(|point| (point.fetched_at, point.id) > boundary)
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        },
    );
    let usage_history = boundary.map_or_else(
        || Cow::Borrowed(usage_history),
        |boundary| {
            Cow::Owned(
                usage_history
                    .iter()
                    .filter(|sample| (sample.record.fetched_at, sample.record.id) > boundary)
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        },
    );
    let additional = forecast_additional_quotas(&payload.usage, &usage_history, lookback, now);
    Some(UsageForecasts {
        forecast_as_of: as_of,
        primary_forecast: forecast_account_primary(
            &payload.provider,
            &payload.usage,
            &history,
            &usage_history,
            lookback,
            now,
        ),
        secondary_forecast: forecast_account_secondary(
            &payload.provider,
            &payload.usage,
            &usage_history,
            lookback,
            now,
        ),
        tertiary_forecast: forecast_account_tertiary(
            &payload.provider,
            &payload.usage,
            &usage_history,
            lookback,
            now,
        ),
        scoped_forecasts: additional.scoped_forecasts,
        provider_cost_forecast: additional.provider_cost_forecast,
        history_error: None,
    })
}

fn same_payload_meter(payload: &ProviderPayload, point: &StoredSnapshot) -> bool {
    let identity = payload.usage.identity.as_ref();
    point.provider.cli_name() == payload.provider
        && point.source == payload.source
        && point.account_email.as_deref()
            == identity.and_then(|identity| identity.account_email.as_deref())
        && point.account_org.as_deref()
            == identity.and_then(|identity| identity.account_organization.as_deref())
}

/// Forecast the primary quota without joining different model/category meters.
///
/// Gemini's family summary can select a different model on every observation;
/// Copilot's premium slot can change between request and credit allowances.
/// Their named quotas, including their exact kinds, supply the historical series.
/// `MiniMax`'s older captures omit the promoted model, so its scalar history cannot
/// establish model identity. Its preferred "general" quota can be identified by
/// name; other model quotas are forecast separately from their complete scopes.
pub(crate) fn forecast_account_primary(
    provider: &str,
    usage: &UsageSnapshot,
    history: &[StoredSnapshot],
    usage_history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> Option<UsageForecast> {
    if provider == "vertexai" {
        return None;
    }
    let primary = usage.primary.as_ref()?;
    if usage.updated_at > reference_time {
        return Some(insufficient_forecast());
    }
    Some(match provider {
        "gemini" | "copilot" | "minimax" => forecast_summary_scope(
            provider,
            SummarySlot::Primary,
            usage,
            usage_history,
            lookback,
            reference_time,
        )?,
        _ => forecast_primary(primary, history, lookback, usage.updated_at),
    })
}

/// Forecast an independent secondary allowance, or the exact named quota that
/// supplies a provider's model/category summary. Kimi's secondary is its 5-hour
/// allowance; the remaining fixed slots are weekly allowances.
pub(crate) fn forecast_account_secondary(
    provider: &str,
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> Option<UsageForecast> {
    match provider {
        "gemini" | "copilot" | "minimax" => {
            return forecast_summary_scope(
                provider,
                SummarySlot::Secondary,
                usage,
                history,
                lookback,
                reference_time,
            );
        }
        "claude" | "codex" | "factory" | "opencode" | "kimi" | "zai" => {}
        _ => return None,
    }
    forecast_standard_window(usage, history, lookback, reference_time, |snapshot| {
        snapshot.secondary.as_ref()
    })
}

/// Factory, `OpenCode` and z.ai expose stable monthly tertiary allowances. Their
/// actual reset dates define the period; a calendar month never implies a fixed
/// duration. Gemini's Flash Lite summary instead requires exact model identity.
pub(crate) fn forecast_account_tertiary(
    provider: &str,
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> Option<UsageForecast> {
    match provider {
        "gemini" => {
            return forecast_summary_scope(
                provider,
                SummarySlot::Tertiary,
                usage,
                history,
                lookback,
                reference_time,
            );
        }
        "factory" | "opencode" | "zai" => {}
        _ => return None,
    }
    forecast_standard_window(usage, history, lookback, reference_time, |snapshot| {
        snapshot.tertiary.as_ref()
    })
}

#[derive(Clone, Copy)]
enum SummarySlot {
    Primary,
    Secondary,
    Tertiary,
}

impl SummarySlot {
    const fn window(self, usage: &UsageSnapshot) -> Option<&RateWindow> {
        match self {
            Self::Primary => usage.primary.as_ref(),
            Self::Secondary => usage.secondary.as_ref(),
            Self::Tertiary => usage.tertiary.as_ref(),
        }
    }

    fn matches_scope(self, provider: &str, scope: &ScopedWindow) -> bool {
        match provider {
            "gemini" => {
                let label = scope.label.to_ascii_lowercase();
                match self {
                    Self::Primary => label.contains("pro") && !label.contains("flash"),
                    Self::Secondary => label.contains("flash") && !label.contains("flash-lite"),
                    Self::Tertiary => label.contains("flash-lite"),
                }
            }
            "copilot" => matches!(
                (self, scope.kind.as_deref()),
                (
                    Self::Primary,
                    Some("premium_models" | "premium_interactions")
                ) | (Self::Secondary, Some("chat"))
            ),
            // MiniMax always prefers "general" when it is present. Older
            // captures omitted promoted scopes, so an equally valued named
            // model does not prove it supplied that historical summary slot.
            "minimax" => match self {
                Self::Primary => {
                    scope.kind.as_deref() == Some("minimax_interval")
                        && scope.label.eq_ignore_ascii_case("general (interval)")
                }
                Self::Secondary => {
                    scope.kind.as_deref() == Some("minimax_weekly")
                        && scope.label.eq_ignore_ascii_case("general (weekly)")
                }
                Self::Tertiary => false,
            },
            _ => false,
        }
    }
}

/// A summary is a copy, not an independent historical meter. If equal readings
/// leave its selected scope ambiguous, retain current-usage/window-pace evidence
/// only; each named scope still receives its own independent forecast.
fn forecast_summary_scope(
    provider: &str,
    slot: SummarySlot,
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> Option<UsageForecast> {
    let window = slot.window(usage)?;
    if usage.updated_at > reference_time || !valid_window(window) {
        return Some(insufficient_forecast());
    }
    let mut matches = usage
        .scoped
        .iter()
        .filter(|scope| slot.matches_scope(provider, scope) && scope.window == *window);
    let scope = matches.next().filter(|_| matches.next().is_none());
    Some(scope.map_or_else(
        || forecast_primary(window, &[], lookback, usage.updated_at),
        |scope| forecast_scope(scope, usage, history, lookback, reference_time).forecast,
    ))
}

/// Calculate usage velocity over a time window.
///
/// Returns nonnegative percent-per-hour for the latest continuous account
/// and quota window. Returns None when there is insufficient valid data.
#[must_use]
pub fn calculate_velocity(history: &[StoredSnapshot], window: Duration) -> Option<f64> {
    if history.len() < 2 || window <= Duration::zero() {
        return None;
    }

    let recent = recent_points(history, window, Utc::now());
    segment_velocity(&recent)
}

/// Compute a smoothed velocity using an exponential moving average.
///
/// `alpha` is the smoothing factor (0.0 < alpha <= 1.0).
#[must_use]
pub fn smoothed_velocity(history: &[StoredSnapshot], window: Duration, alpha: f64) -> Option<f64> {
    if !(0.0 < alpha && alpha <= 1.0) {
        return None;
    }

    let recent = recent_points(history, window, Utc::now());
    if recent.len() < 2 {
        return None;
    }

    let segment = strip_resets(&recent);
    if segment.len() < 2 {
        return None;
    }

    let velocities = interval_velocities(&segment);
    if velocities.is_empty() {
        return None;
    }

    let mut ema = velocities[0];
    for v in &velocities[1..] {
        ema = (1.0 - alpha).mul_add(ema, alpha * v);
    }

    Some(ema)
}

// =============================================================================
// Primary-window forecast
// =============================================================================

/// What a quota forecast can establish from the available evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForecastStatus {
    InsufficientData,
    ResetPassed,
    LimitReached,
    Exhausting,
    Sustainable,
}

/// Evidence used to estimate a quota's future usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForecastMethod {
    RecentHistory,
    WindowPace,
    CurrentUsage,
}

/// How historical variation was summarized. This is descriptive evidence, not
/// a probability or a calibrated prediction interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoricalRangeMethod {
    ObservedIntervalRange,
}

/// Constant-rate scenarios from the slowest and fastest observed intervals.
///
/// The range covers adjacent-interval average rates in the same continuous
/// history segment as the point forecast. It requires at least four distinct
/// observations (three intervals); more frequent duplicate reads add no
/// evidence. Polling intervals can have different lengths, and each rate uses
/// its actual elapsed time. These are not instantaneous rates or confidence
/// bounds: a future interval can be faster or slower than every observed one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoricalForecastRange {
    pub method: HistoricalRangeMethod,
    pub sample_count: usize,
    pub observed_span_seconds: f64,
    pub velocity_lower_percent_per_hour: f64,
    pub velocity_upper_percent_per_hour: f64,
    /// Earliest depletion if the fastest observed interval rate persists.
    /// None when that rate is zero, cannot give a finite duration, or the known
    /// reset occurs first (including a depletion exactly at the reset).
    pub time_to_limit_lower_seconds: Option<f64>,
    /// Latest depletion if the slowest observed interval rate persists.
    /// None means there is no finite upper depletion scenario within this quota
    /// period, not that depletion is impossible at a faster rate.
    pub time_to_limit_upper_seconds: Option<f64>,
}

impl HistoricalForecastRange {
    /// Explain the observed scenarios without implying statistical coverage.
    #[must_use]
    pub fn summary(&self) -> String {
        let time = |seconds: Option<f64>| {
            seconds.map_or_else(
                || "no finite depletion time".to_string(),
                |seconds| format!("~{} until limit", format_duration_secs(seconds)),
            )
        };
        let missing_time = if self.time_to_limit_lower_seconds.is_none()
            || self.time_to_limit_upper_seconds.is_none()
        {
            " No finite time means an idle rate, reset first, or a duration too large to represent."
        } else {
            ""
        };
        format!(
            "Observed rate scenarios: {:.1}–{:.1} percentage points/hour from {} observations spanning {}. Fastest: {}; slowest: {}, if those rates persist.{missing_time}",
            self.velocity_lower_percent_per_hour,
            self.velocity_upper_percent_per_hour,
            self.sample_count,
            format_duration_secs(self.observed_span_seconds),
            time(self.time_to_limit_lower_seconds),
            time(self.time_to_limit_upper_seconds),
        )
    }
}

/// Reset-aware forecast for one quota window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageForecast {
    pub status: ForecastStatus,
    pub method: Option<ForecastMethod>,
    pub velocity_percent_per_hour: Option<f64>,
    pub time_to_limit_seconds: Option<f64>,
    pub will_last_to_reset: Option<bool>,
    /// Observed historical rate scenarios, without a claimed coverage level.
    /// Window-pace estimates and sparse history never supply a range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_range: Option<HistoricalForecastRange>,
}

impl UsageForecast {
    /// A concise explanation with the evidence source kept explicit.
    #[must_use]
    pub fn summary(&self) -> String {
        let status = match self.status {
            ForecastStatus::InsufficientData => "Insufficient data".to_string(),
            ForecastStatus::ResetPassed => "Reset passed; refresh usage".to_string(),
            ForecastStatus::LimitReached => "Limit reached".to_string(),
            ForecastStatus::Sustainable => "Sustainable until reset".to_string(),
            ForecastStatus::Exhausting => self.time_to_limit_seconds.map_or_else(
                || "Approaching limit".to_string(),
                |seconds| {
                    let before_reset = if self.will_last_to_reset == Some(false) {
                        " before reset"
                    } else {
                        ""
                    };
                    format!(
                        "~{} until limit{before_reset}",
                        format_duration_secs(seconds)
                    )
                },
            ),
        };
        match self.method {
            Some(ForecastMethod::RecentHistory) => format!("{status} (recent history)"),
            Some(ForecastMethod::WindowPace) => format!("{status} (window pace)"),
            Some(ForecastMethod::CurrentUsage) | None => status,
        }
    }
}

/// Forecast one account's primary window.
///
/// The caller must supply history belonging to this account only. Unknown
/// identities should pass an empty history rather than provider-wide samples.
/// `now` must be the current quota's observation time, not the time it is read.
#[must_use]
pub fn forecast_primary(
    primary: &RateWindow,
    history: &[StoredSnapshot],
    lookback: Duration,
    now: DateTime<Utc>,
) -> UsageForecast {
    let mut forecast = UsageForecast {
        status: ForecastStatus::InsufficientData,
        method: None,
        velocity_percent_per_hour: None,
        time_to_limit_seconds: None,
        will_last_to_reset: None,
        historical_range: None,
    };
    if !primary.used_percent.is_finite() || primary.used_percent < 0.0 {
        return forecast;
    }
    let until_reset = primary.resets_at.map(|reset| {
        #[allow(clippy::cast_precision_loss)]
        let seconds = (reset - now).num_milliseconds() as f64 / 1000.0;
        seconds
    });
    if until_reset.is_some_and(|seconds| seconds <= 0.0) {
        forecast.status = ForecastStatus::ResetPassed;
        forecast.method = Some(ForecastMethod::CurrentUsage);
        return forecast;
    }
    if primary.used_percent >= 100.0 {
        forecast.status = ForecastStatus::LimitReached;
        forecast.method = Some(ForecastMethod::CurrentUsage);
        forecast.time_to_limit_seconds = Some(0.0);
        forecast.will_last_to_reset = until_reset.map(|_| false);
        return forecast;
    }

    let mut recent = Vec::new();
    for point in recent_points(history, lookback, now) {
        if same_primary_window(point, primary) {
            recent.push(point);
        } else {
            // Filtering a changed allowance would reconnect A → B → A.
            recent.clear();
        }
    }
    // A drop since the latest historical sample is also a discontinuity.
    let current_continues_history = recent
        .last()
        .and_then(|point| point.primary_used_pct)
        .is_none_or(|used| used <= primary.used_percent);
    // Include current usage when persistence failed or history has not caught up.
    // Regression uses whole seconds, so a sample already recorded now is sufficient.
    let endpoint = recent.last().copied().cloned().map(|mut point| {
        point.fetched_at = now;
        point.primary_used_pct = Some(primary.used_percent);
        point.primary_window_minutes = primary.window_minutes;
        point.primary_resets_at = primary.resets_at;
        point
    });
    if current_continues_history
        && let Some(endpoint) = endpoint.as_ref()
        && recent
            .last()
            .is_some_and(|point| point.fetched_at.timestamp() < now.timestamp())
    {
        recent.push(endpoint);
    }
    let velocity = current_continues_history
        .then(|| segment_velocity(&recent))
        .flatten();
    if let Some(velocity) = velocity {
        forecast.method = Some(ForecastMethod::RecentHistory);
        forecast.velocity_percent_per_hour = Some(velocity);
        forecast.historical_range = historical_range(&recent, primary.used_percent, until_reset);
        if velocity > 0.0 {
            let eta = (100.0 - primary.used_percent) / velocity * 3600.0;
            if until_reset.is_some_and(|seconds| eta >= seconds) {
                forecast.status = ForecastStatus::Sustainable;
                forecast.will_last_to_reset = Some(true);
            } else {
                forecast.status = ForecastStatus::Exhausting;
                forecast.time_to_limit_seconds = Some(eta);
                forecast.will_last_to_reset = until_reset.map(|_| false);
            }
        } else if until_reset.is_some() {
            forecast.status = ForecastStatus::Sustainable;
            forecast.will_last_to_reset = Some(true);
        }
        return forecast;
    }
    if let Some(pace) = UsagePace::of(primary, now) {
        forecast.method = Some(ForecastMethod::WindowPace);
        forecast.time_to_limit_seconds = pace.eta_seconds;
        forecast.will_last_to_reset = Some(pace.will_last_to_reset);
        if pace.will_last_to_reset {
            forecast.status = ForecastStatus::Sustainable;
        } else if pace.eta_seconds.is_some() {
            forecast.status = ForecastStatus::Exhausting;
        }
    }
    forecast
}

fn same_primary_window(point: &StoredSnapshot, primary: &RateWindow) -> bool {
    if let (Some(old), Some(current)) = (point.primary_window_minutes, primary.window_minutes)
        && old != current
    {
        return false;
    }
    if let (Some(old), Some(current)) = (point.primary_resets_at, primary.resets_at)
        && (old - current).num_seconds().abs() > 60
    {
        return false;
    }
    if let (Some(reset), Some(minutes)) = (primary.resets_at, primary.window_minutes)
        && minutes > 0
        && point.fetched_at < reset - Duration::minutes(i64::from(minutes))
    {
        return false;
    }
    true
}

fn segment_velocity(points: &[&StoredSnapshot]) -> Option<f64> {
    let segment = strip_resets(points);
    let velocity = linear_regression_slope(&segment)? * 3600.0;
    (velocity.is_finite() && velocity >= 0.0).then_some(velocity)
}

fn historical_range(
    points: &[&StoredSnapshot],
    used_percent: f64,
    until_reset: Option<f64>,
) -> Option<HistoricalForecastRange> {
    let segment = strip_resets(points);
    if segment.len() < 4 {
        return None;
    }
    let mut lower = f64::INFINITY;
    let mut upper: f64 = 0.0;
    for interval in segment.windows(2) {
        let [previous, current] = interval else {
            return None;
        };
        let seconds = (current.fetched_at - previous.fetched_at)
            .to_std()
            .ok()?
            .as_secs_f64();
        if seconds <= 0.0 {
            return None;
        }
        let rate = (current.primary_used_pct? - previous.primary_used_pct?) / seconds * 3600.0;
        if !rate.is_finite() || rate < 0.0 {
            return None;
        }
        lower = lower.min(rate);
        upper = upper.max(rate);
    }
    let observed_span_seconds = (segment.last()?.fetched_at - segment.first()?.fetched_at)
        .to_std()
        .ok()?
        .as_secs_f64();
    let time_to_limit = |rate: f64| {
        if rate <= 0.0 {
            return None;
        }
        let seconds = (100.0 - used_percent) / rate * 3600.0;
        (seconds.is_finite() && seconds > 0.0 && until_reset.is_none_or(|reset| seconds < reset))
            .then_some(seconds)
    };
    Some(HistoricalForecastRange {
        method: HistoricalRangeMethod::ObservedIntervalRange,
        sample_count: segment.len(),
        observed_span_seconds,
        velocity_lower_percent_per_hour: lower,
        velocity_upper_percent_per_hour: upper,
        time_to_limit_lower_seconds: time_to_limit(upper),
        time_to_limit_upper_seconds: time_to_limit(lower),
    })
}

// =============================================================================
// Additional-window and provider-budget forecasts
// =============================================================================

/// One account-selected row and its complete provider document.
///
/// Callers must resolve an exact account before constructing this history.
/// Legacy documents remain present as continuity barriers; they never supply
/// model-quota or budget evidence.
#[derive(Debug, Clone)]
pub struct UsageHistorySample {
    pub record: StoredSnapshot,
    pub usage: StoredUsageSnapshot,
}

/// Why an additional quota cannot currently produce a useful estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AdditionalForecastReason {
    InsufficientHistory,
    UnknownReset,
    AmbiguousScope,
    InvalidQuota,
    Uncapped,
    InvalidBudget,
    FutureObservation,
}

/// A forecast for one exact provider model/window key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedQuotaForecast {
    #[serde(flatten)]
    pub scope: ScopedWindow,
    pub forecast_as_of: DateTime<Utc>,
    /// Distinct observations in the latest continuous segment, including current.
    pub sample_count: usize,
    pub forecast: UsageForecast,
    pub reason: Option<AdditionalForecastReason>,
}

/// A spending-cap forecast in the provider's own currency or credit units.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCostForecast {
    #[serde(flatten)]
    pub budget: ProviderCostSnapshot,
    /// The budget observation's time, which can precede the enclosing usage poll.
    pub forecast_as_of: DateTime<Utc>,
    pub sample_count: usize,
    pub velocity_units_per_hour: Option<f64>,
    pub forecast: UsageForecast,
    pub reason: Option<AdditionalForecastReason>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdditionalQuotaForecasts {
    pub scoped_forecasts: Vec<ScopedQuotaForecast>,
    pub provider_cost_forecast: Option<ProviderCostForecast>,
}

/// Forecast model-specific and spending quotas independently.
///
/// Model labels and window kinds match exactly. Missing documents, quota changes,
/// account-identity changes and reset boundaries stop a series. Budget timestamps
/// are deduplicated independently of poll timestamps; period labels never imply
/// a duration. Estimates are evaluated at the observation, not at read time.
#[must_use]
pub fn forecast_additional_quotas(
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> AdditionalQuotaForecasts {
    AdditionalQuotaForecasts {
        scoped_forecasts: usage
            .scoped
            .iter()
            // Monitoring gauges are occupancy/rate measurements, not cumulative
            // consumption. Do not project them with the quota-burn model, even
            // when reading stored observations without a provider payload.
            .filter(|scope| {
                !matches!(
                    scope.kind.as_deref(),
                    Some("vertexai_allocation" | "vertexai_rate_v2")
                )
            })
            .map(|scope| forecast_scope(scope, usage, history, lookback, reference_time))
            .collect(),
        provider_cost_forecast: usage
            .provider_cost
            .as_ref()
            .map(|budget| forecast_budget(budget, usage, history, lookback, reference_time)),
    }
}

/// A slot uses only its own complete observations. Missing windows, legacy
/// documents, identity changes and changed reset metadata break continuity.
/// Evaluate at the actual observation time rather than synthesizing a new poll
/// when a stored resource is read or a delayed provider response is received.
fn forecast_standard_window(
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
    select: fn(&UsageSnapshot) -> Option<&RateWindow>,
) -> Option<UsageForecast> {
    let window = select(usage)?;
    if usage.updated_at > reference_time || !valid_window(window) {
        return Some(insufficient_forecast());
    }
    let points = project_history(usage, history, usage.updated_at, lookback, |old| {
        let previous = select(old)?;
        (previous.window_minutes == window.window_minutes
            && same_reset(previous.resets_at, window.resets_at))
        .then(|| (previous.clone(), old.updated_at))
    });
    Some(forecast_projected(window, points, lookback, usage.updated_at).0)
}

fn forecast_scope(
    scope: &ScopedWindow,
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> ScopedQuotaForecast {
    let mut result = ScopedQuotaForecast {
        scope: scope.clone(),
        forecast_as_of: usage.updated_at,
        sample_count: 0,
        forecast: insufficient_forecast(),
        reason: None,
    };
    let invalid = if usage.updated_at > reference_time {
        Some(AdditionalForecastReason::FutureObservation)
    } else if unique_scope(usage, scope).is_none() {
        Some(AdditionalForecastReason::AmbiguousScope)
    } else if !valid_window(&scope.window) {
        Some(AdditionalForecastReason::InvalidQuota)
    } else {
        None
    };
    if let Some(reason) = invalid {
        result.reason = Some(reason);
        return result;
    }
    let points = project_history(usage, history, usage.updated_at, lookback, |old| {
        let previous = unique_scope(old, scope)?;
        (previous.window.window_minutes == scope.window.window_minutes
            && same_reset(previous.window.resets_at, scope.window.resets_at))
        .then(|| (previous.window.clone(), old.updated_at))
    });
    (result.forecast, result.sample_count) =
        forecast_projected(&scope.window, points, lookback, usage.updated_at);
    result.reason = forecast_gap(result.forecast);
    result
}

fn forecast_budget(
    budget: &ProviderCostSnapshot,
    usage: &UsageSnapshot,
    history: &[UsageHistorySample],
    lookback: Duration,
    reference_time: DateTime<Utc>,
) -> ProviderCostForecast {
    let mut result = ProviderCostForecast {
        budget: budget.clone(),
        forecast_as_of: budget.updated_at,
        sample_count: 0,
        velocity_units_per_hour: None,
        forecast: insufficient_forecast(),
        reason: None,
    };
    let invalid = if usage.updated_at > reference_time
        || budget.updated_at > usage.updated_at
        || budget.updated_at > reference_time
    {
        Some(AdditionalForecastReason::FutureObservation)
    } else if !valid_budget(budget) {
        Some(AdditionalForecastReason::InvalidBudget)
    } else if budget.limit <= 0.0 {
        Some(AdditionalForecastReason::Uncapped)
    } else {
        None
    };
    if let Some(reason) = invalid {
        result.reason = Some(reason);
        return result;
    }
    let points = project_history(usage, history, budget.updated_at, lookback, |old| {
        let previous = old.provider_cost.as_ref()?;
        (valid_budget(previous)
            && previous.limit.total_cmp(&budget.limit).is_eq()
            && previous.currency_code == budget.currency_code
            && previous.period == budget.period
            && same_reset(previous.resets_at, budget.resets_at)
            && previous.updated_at <= old.updated_at)
            .then(|| (budget_window(previous), previous.updated_at))
    });
    (result.forecast, result.sample_count) =
        forecast_projected(&budget_window(budget), points, lookback, budget.updated_at);
    result.velocity_units_per_hour = result
        .forecast
        .velocity_percent_per_hour
        .map(|velocity| (velocity / 100.0) * budget.limit)
        .filter(|velocity| velocity.is_finite());
    result.reason = forecast_gap(result.forecast);
    result
}

fn unique_scope<'a>(usage: &'a UsageSnapshot, scope: &ScopedWindow) -> Option<&'a ScopedWindow> {
    let mut matches = usage
        .scoped
        .iter()
        .filter(|candidate| candidate.label == scope.label && candidate.kind == scope.kind);
    let selected = matches.next()?;
    matches.next().is_none().then_some(selected)
}

fn same_reset(previous: Option<DateTime<Utc>>, current: Option<DateTime<Utc>>) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => (previous - current).num_seconds().abs() <= 60,
        (None, None) => true,
        _ => false,
    }
}

fn valid_window(window: &RateWindow) -> bool {
    window.used_percent.is_finite() && window.used_percent >= 0.0
}

fn valid_budget(budget: &ProviderCostSnapshot) -> bool {
    budget.used.is_finite()
        && budget.used >= 0.0
        && budget.limit.is_finite()
        && budget.limit >= 0.0
        && !budget.currency_code.trim().is_empty()
}

fn budget_window(budget: &ProviderCostSnapshot) -> RateWindow {
    RateWindow {
        used_percent: if budget.used >= budget.limit {
            100.0
        } else {
            budget.used / budget.limit * 100.0
        },
        // "Monthly" and other display labels do not establish a period length.
        window_minutes: None,
        resets_at: budget.resets_at,
        reset_description: None,
    }
}

fn same_observed_identity(current: &UsageSnapshot, previous: &UsageSnapshot) -> bool {
    current
        .identity
        .as_ref()
        .and_then(|id| id.account_email.as_deref())
        == previous
            .identity
            .as_ref()
            .and_then(|id| id.account_email.as_deref())
        && current
            .identity
            .as_ref()
            .and_then(|id| id.account_organization.as_deref())
            == previous
                .identity
                .as_ref()
                .and_then(|id| id.account_organization.as_deref())
}

/// Preserve poll order for continuity decisions, then deduplicate the quota's own
/// observation timestamps. Filtering incompatible records would reconnect A→B→A.
fn project_history(
    current: &UsageSnapshot,
    history: &[UsageHistorySample],
    as_of: DateTime<Utc>,
    lookback: Duration,
    project: impl Fn(&UsageSnapshot) -> Option<(RateWindow, DateTime<Utc>)>,
) -> Vec<StoredSnapshot> {
    if lookback <= Duration::zero() {
        return Vec::new();
    }
    let Some(cutoff) = as_of.checked_sub_signed(lookback) else {
        return Vec::new();
    };
    let mut ordered: Vec<_> = history
        .iter()
        .filter(|sample| sample.record.fetched_at <= current.updated_at)
        .collect();
    ordered.sort_by_key(|sample| (sample.record.fetched_at, sample.record.id));
    let mut points = BTreeMap::new();
    for sample in ordered {
        if !sample.usage.complete || !same_observed_identity(current, &sample.usage.usage) {
            points.clear();
            continue;
        }
        let Some((window, observed_at)) = project(&sample.usage.usage) else {
            points.clear();
            continue;
        };
        if !valid_window(&window) {
            points.clear();
            continue;
        }
        if observed_at < cutoff || observed_at > as_of {
            continue;
        }
        let mut point = sample.record.clone();
        point.fetched_at = observed_at;
        point.primary_used_pct = Some(window.used_percent);
        point.primary_window_minutes = window.window_minutes;
        point.primary_resets_at = window.resets_at;
        points.insert(observed_at, point);
    }
    points.into_values().collect()
}

fn forecast_projected(
    window: &RateWindow,
    mut points: Vec<StoredSnapshot>,
    lookback: Duration,
    as_of: DateTime<Utc>,
) -> (UsageForecast, usize) {
    points.retain(|point| same_primary_window(point, window));
    if let Some(mut current) = points.last().cloned() {
        current.fetched_at = as_of;
        current.primary_used_pct = Some(window.used_percent);
        current.primary_window_minutes = window.window_minutes;
        current.primary_resets_at = window.resets_at;
        if points.last().is_some_and(|point| point.fetched_at == as_of) {
            points.pop();
        }
        points.push(current);
    }
    let mut segment = Vec::new();
    for point in points {
        if segment
            .last()
            .is_some_and(|previous| detect_reset(previous, &point))
        {
            segment.clear();
        }
        segment.push(point);
    }
    let sample_count = segment.len().max(1);
    (
        forecast_primary(window, &segment, lookback, as_of),
        sample_count,
    )
}

const fn insufficient_forecast() -> UsageForecast {
    UsageForecast {
        status: ForecastStatus::InsufficientData,
        method: None,
        velocity_percent_per_hour: None,
        time_to_limit_seconds: None,
        will_last_to_reset: None,
        historical_range: None,
    }
}

fn forecast_gap(forecast: UsageForecast) -> Option<AdditionalForecastReason> {
    (forecast.status == ForecastStatus::InsufficientData).then_some(
        if forecast.method == Some(ForecastMethod::RecentHistory) {
            AdditionalForecastReason::UnknownReset
        } else {
            AdditionalForecastReason::InsufficientHistory
        },
    )
}

// =============================================================================
// Pace (single-snapshot forecast)
// =============================================================================

/// How far actual usage is from a straight-line burn of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PaceStage {
    OnTrack,
    SlightlyAhead,
    Ahead,
    FarAhead,
    SlightlyBehind,
    Behind,
    FarBehind,
}

impl PaceStage {
    /// `CodexBar`'s thresholds on `actual - expected` percentage points.
    #[must_use]
    pub fn for_delta(delta: f64) -> Self {
        let magnitude = delta.abs();
        if magnitude <= 2.0 {
            Self::OnTrack
        } else if magnitude <= 6.0 {
            if delta >= 0.0 {
                Self::SlightlyAhead
            } else {
                Self::SlightlyBehind
            }
        } else if magnitude <= 12.0 {
            if delta >= 0.0 {
                Self::Ahead
            } else {
                Self::Behind
            }
        } else if delta >= 0.0 {
            Self::FarAhead
        } else {
            Self::FarBehind
        }
    }
}

/// Pace of a rate window, computed from one snapshot.
///
/// A port of `CodexBar`'s `UsagePace.weekly`: the share of the window that
/// has elapsed is the usage a steady burn would have reached; the average
/// rate so far projects when the window runs out.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePace {
    pub stage: PaceStage,
    /// `actual - expected`: positive means burning faster than the window allows.
    pub delta_percent: f64,
    pub expected_used_percent: f64,
    pub actual_used_percent: f64,
    /// Seconds until the window is spent at the average rate so far, when
    /// that happens before the reset.
    pub eta_seconds: Option<f64>,
    /// Whether the average rate so far lasts until the reset.
    pub will_last_to_reset: bool,
}

impl UsagePace {
    /// Compute the pace of `window` at `now`.
    ///
    /// `None` without a reset time or window length, after the reset, or
    /// when the reset is further away than one window (the window has not
    /// started).
    #[must_use]
    pub fn of(window: &RateWindow, now: DateTime<Utc>) -> Option<Self> {
        if !window.used_percent.is_finite() || window.used_percent < 0.0 {
            return None;
        }
        let resets_at = window.resets_at?;
        let minutes = window.window_minutes.filter(|m| *m > 0)?;
        let duration = f64::from(minutes) * 60.0;
        #[allow(clippy::cast_precision_loss)] // sub-second precision is irrelevant here
        let until_reset = (resets_at - now).num_milliseconds() as f64 / 1000.0;
        if until_reset <= 0.0 || until_reset > duration {
            return None;
        }
        let elapsed = (duration - until_reset).clamp(0.0, duration);
        let expected = (elapsed / duration * 100.0).clamp(0.0, 100.0);
        let actual = window.used_percent.clamp(0.0, 100.0);
        if elapsed <= 0.0 && actual > 0.0 {
            return None;
        }
        let delta = actual - expected;

        let mut eta_seconds = None;
        let mut will_last_to_reset = false;
        if actual >= 100.0 {
            eta_seconds = Some(0.0);
        } else if elapsed > 0.0 && actual > 0.0 {
            let rate = actual / elapsed;
            let candidate = (100.0 - actual) / rate;
            if candidate >= until_reset {
                will_last_to_reset = true;
            } else {
                eta_seconds = Some(candidate);
            }
        } else if elapsed > 0.0 {
            will_last_to_reset = true;
        }

        Some(Self {
            stage: PaceStage::for_delta(delta),
            delta_percent: delta,
            expected_used_percent: expected,
            actual_used_percent: actual,
            eta_seconds,
            will_last_to_reset,
        })
    }

    /// `CodexBar`'s summary: `On pace` / `N% in deficit` / `N% in reserve`,
    /// then `Runs out in …` or `Lasts until reset`.
    #[must_use]
    pub fn summary(&self) -> String {
        #[allow(clippy::cast_possible_truncation)] // a percentage
        let points = self.delta_percent.abs().round() as i64;
        let left = if points == 0 || self.stage == PaceStage::OnTrack {
            "On pace".to_string()
        } else if self.delta_percent > 0.0 {
            format!("{points}% in deficit")
        } else {
            format!("{points}% in reserve")
        };
        let right = if self.will_last_to_reset {
            Some("Lasts until reset".to_string())
        } else {
            self.eta_seconds.map(|eta| {
                if eta < 60.0 {
                    "Runs out now".to_string()
                } else {
                    format!("Runs out in {}", format_duration_secs(eta))
                }
            })
        };
        right.map_or_else(|| left.clone(), |right| format!("{left} · {right}"))
    }
}

/// Compact duration: `3d 4h`, `5h 12m`, `42m`.
#[must_use]
pub fn format_duration_secs(seconds: f64) -> String {
    #[allow(clippy::cast_possible_truncation)] // bounded, non-negative
    let total_minutes = (seconds.max(0.0) / 60.0).round() as i64;
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes % (24 * 60)) / 60;
    let minutes = total_minutes % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Detect a likely usage reset between two snapshots.
#[must_use]
pub fn detect_reset(prev: &StoredSnapshot, curr: &StoredSnapshot) -> bool {
    if prev.provider != curr.provider
        || prev.source != curr.source
        || prev.account_email != curr.account_email
        || prev.account_org != curr.account_org
    {
        return true;
    }
    if let (Some(old), Some(current)) = (prev.primary_window_minutes, curr.primary_window_minutes)
        && old != current
    {
        return true;
    }
    if prev
        .primary_resets_at
        .is_some_and(|reset| prev.fetched_at < reset && curr.fetched_at >= reset)
    {
        return true;
    }
    if let (Some(old), Some(current)) = (prev.primary_resets_at, curr.primary_resets_at)
        && (old - current).num_seconds().abs() > 60
    {
        return true;
    }
    matches!(
        (prev.primary_used_pct, curr.primary_used_pct),
        (Some(old), Some(current)) if current < old
    )
}

fn recent_points(
    history: &[StoredSnapshot],
    window: Duration,
    now: DateTime<Utc>,
) -> Vec<&StoredSnapshot> {
    if window <= Duration::zero() {
        return Vec::new();
    }
    let cutoff = now - window;
    let mut ordered: Vec<&StoredSnapshot> = history
        .iter()
        .filter(|s| s.fetched_at >= cutoff && s.fetched_at <= now)
        .collect();
    ordered.sort_by_key(|point| (point.fetched_at, point.id));
    let mut points: Vec<&StoredSnapshot> = Vec::new();
    for point in ordered {
        if point
            .primary_used_pct
            .is_some_and(|used| used.is_finite() && used >= 0.0)
        {
            // A provider can return the same observation on many polls. Keep
            // its latest stored version without giving it extra regression weight.
            if points
                .last()
                .is_some_and(|previous| previous.fetched_at == point.fetched_at)
            {
                points.pop();
            }
            points.push(point);
        } else {
            // An omitted/invalid quota is a continuity barrier, not evidence
            // that consumption continued behind an unobserved allowance.
            points.clear();
        }
    }
    points
}

fn strip_resets<'a>(points: &'a [&'a StoredSnapshot]) -> Vec<&'a StoredSnapshot> {
    let mut segment: Vec<&StoredSnapshot> = Vec::new();
    for point in points {
        if let Some(prev) = segment.last().copied()
            && detect_reset(prev, point)
        {
            segment.clear();
        }
        segment.push(*point);
    }
    segment
}

#[allow(clippy::similar_names)]
fn linear_regression_slope(points: &[&StoredSnapshot]) -> Option<f64> {
    #[allow(clippy::cast_precision_loss)] // point count will never exceed f64 precision
    let n = points.len() as f64;
    if n < 2.0 {
        return None;
    }

    #[allow(clippy::cast_precision_loss)] // timestamp fits within f64 precision for current era
    let base_time = points[0].fetched_at.timestamp() as f64;

    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    let mut sum_xy = 0.0;
    let mut sum_xx = 0.0;

    for point in points {
        #[allow(clippy::cast_precision_loss)] // timestamp fits within f64 precision for current era
        let x = point.fetched_at.timestamp() as f64 - base_time;
        let y = point.primary_used_pct?;

        sum_x += x;
        sum_y += y;
        sum_xy = x.mul_add(y, sum_xy);
        sum_xx = x.mul_add(x, sum_xx);
    }

    let denominator = n.mul_add(sum_xx, -(sum_x * sum_x));
    if denominator.abs() < f64::EPSILON {
        return None;
    }

    Some(n.mul_add(sum_xy, -(sum_x * sum_y)) / denominator)
}

fn interval_velocities(points: &[&StoredSnapshot]) -> Vec<f64> {
    let mut velocities = Vec::new();

    for window in points.windows(2) {
        let prev = window[0];
        let curr = window[1];

        if detect_reset(prev, curr) {
            continue;
        }

        let Some(prev_pct) = prev.primary_used_pct else {
            continue;
        };
        let Some(curr_pct) = curr.primary_used_pct else {
            continue;
        };

        let elapsed_secs = (curr.fetched_at - prev.fetched_at).num_seconds();
        if elapsed_secs <= 0 {
            continue;
        }

        #[allow(clippy::cast_precision_loss)] // elapsed seconds won't exceed f64 precision
        let per_second = (curr_pct - prev_pct) / elapsed_secs as f64;
        velocities.push(per_second * 3600.0);
    }

    velocities
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    use crate::assert_float_eq;
    use crate::core::provider::Provider;
    use crate::storage::StoredSnapshot;

    fn make_snapshot_at(ts: chrono::DateTime<Utc>, pct: f64) -> StoredSnapshot {
        StoredSnapshot {
            id: 0,
            provider: Provider::Claude,
            fetched_at: ts,
            source: "test".to_string(),
            primary_used_pct: Some(pct),
            primary_window_minutes: None,
            primary_resets_at: None,
            secondary_used_pct: None,
            secondary_window_minutes: None,
            secondary_resets_at: None,
            tertiary_used_pct: None,
            tertiary_window_minutes: None,
            tertiary_resets_at: None,
            cost_today_usd: None,
            cost_mtd_usd: None,
            credits_remaining: None,
            account_email: None,
            account_org: None,
            fetch_duration_ms: None,
            created_at: None,
        }
    }

    #[test]
    fn calculate_velocity_requires_two_points() {
        let now = Utc::now();
        let history = vec![make_snapshot_at(now, 50.0)];
        assert!(calculate_velocity(&history, Duration::hours(2)).is_none());
    }

    #[test]
    fn calculate_velocity_two_points() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::hours(2), 45.0),
            make_snapshot_at(now, 65.0),
        ];
        let velocity = calculate_velocity(&history, Duration::hours(4)).unwrap();
        assert_float_eq!(velocity, 10.0, 0.01);
    }

    #[test]
    fn calculate_velocity_linear_regression() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::hours(3), 10.0),
            make_snapshot_at(now - Duration::hours(2), 15.0),
            make_snapshot_at(now - Duration::hours(1), 20.0),
            make_snapshot_at(now, 25.0),
        ];
        let velocity = calculate_velocity(&history, Duration::hours(6)).unwrap();
        assert_float_eq!(velocity, 5.0, 0.01);
    }

    #[test]
    fn calculate_velocity_ignores_resets() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::hours(3), 80.0),
            make_snapshot_at(now - Duration::hours(2), 5.0),
            make_snapshot_at(now - Duration::hours(1), 15.0),
        ];
        let velocity = calculate_velocity(&history, Duration::hours(6)).unwrap();
        assert_float_eq!(velocity, 10.0, 0.01);
    }

    #[test]
    fn detect_reset_thresholds() {
        let now = Utc::now();
        let prev = make_snapshot_at(now - Duration::minutes(30), 70.0);
        let curr = make_snapshot_at(now, 5.0);
        assert!(detect_reset(&prev, &curr));
    }

    #[test]
    fn smoothed_velocity_returns_none_for_invalid_alpha() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::hours(1), 10.0),
            make_snapshot_at(now, 20.0),
        ];
        assert!(smoothed_velocity(&history, Duration::hours(2), 0.0).is_none());
        assert!(smoothed_velocity(&history, Duration::hours(2), 1.5).is_none());
    }

    #[test]
    fn smoothed_velocity_ema() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::hours(2), 10.0),
            make_snapshot_at(now - Duration::hours(1), 30.0),
            make_snapshot_at(now, 40.0),
        ];

        let velocity = smoothed_velocity(&history, Duration::hours(4), 0.5).unwrap();
        // Interval velocities: 20, 10 (pct/hour), EMA with alpha=0.5 => 15
        assert_float_eq!(velocity, 15.0, 0.01);
    }

    #[test]
    fn small_resets_and_account_changes_start_new_segments() {
        let now = Utc::now();
        let mut before = make_snapshot_at(now - Duration::hours(2), 30.0);
        let mut reset = make_snapshot_at(now - Duration::hours(1), 20.0);
        assert!(detect_reset(&before, &reset));
        let after = make_snapshot_at(now, 25.0);
        let velocity =
            calculate_velocity(&[before.clone(), reset.clone(), after], Duration::hours(4));
        assert_float_eq!(velocity.unwrap(), 5.0, 0.01);

        before.account_email = Some("personal@example.com".into());
        reset.account_email = Some("team@example.com".into());
        reset.primary_used_pct = Some(40.0);
        assert!(detect_reset(&before, &reset));
        reset.account_email.clone_from(&before.account_email);
        before.account_org = Some("org-a".into());
        reset.account_org = Some("org-b".into());
        assert!(detect_reset(&before, &reset));
    }

    #[test]
    fn forecast_does_not_predict_exhaustion_after_reset() {
        let now = Utc::now();
        let history = vec![
            make_snapshot_at(now - Duration::minutes(90), 35.0),
            make_snapshot_at(now - Duration::minutes(30), 45.0),
        ];
        let mut primary = RateWindow {
            used_percent: 50.0,
            window_minutes: Some(600),
            resets_at: Some(now + Duration::hours(8)),
            reset_description: None,
        };
        let forecast = forecast_primary(&primary, &history, Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::Exhausting);
        assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 10.0, 0.01);
        assert_float_eq!(forecast.time_to_limit_seconds.unwrap(), 18_000.0, 0.01);
        assert_eq!(forecast.will_last_to_reset, Some(false));

        primary.resets_at = Some(now + Duration::hours(2));
        let forecast = forecast_primary(&primary, &history, Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::Sustainable);
        assert!(forecast.time_to_limit_seconds.is_none());
        assert_eq!(forecast.will_last_to_reset, Some(true));
    }

    #[test]
    fn current_usage_jump_overrides_an_old_flat_trend() {
        let now = Utc::now();
        let primary = RateWindow {
            used_percent: 90.0,
            window_minutes: Some(300),
            resets_at: Some(now + Duration::hours(1)),
            reset_description: None,
        };
        let history = [
            make_snapshot_at(now - Duration::hours(2), 10.0),
            make_snapshot_at(now - Duration::hours(1), 10.0),
        ];
        let forecast = forecast_primary(&primary, &history, Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::Exhausting);
        assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 40.0, 0.01);
        assert_float_eq!(forecast.time_to_limit_seconds.unwrap(), 900.0, 0.01);
        assert_eq!(forecast.will_last_to_reset, Some(false));
    }

    #[test]
    fn forecast_excludes_previous_quota_windows() {
        let now = Utc::now();
        let mut first = make_snapshot_at(now - Duration::hours(2), 70.0);
        let mut second = make_snapshot_at(now - Duration::hours(1), 90.0);
        first.primary_resets_at = Some(now - Duration::minutes(30));
        second.primary_resets_at = first.primary_resets_at;
        let primary = RateWindow {
            used_percent: 10.0,
            window_minutes: Some(300),
            resets_at: Some(now + Duration::hours(4)),
            reset_description: None,
        };
        let forecast = forecast_primary(&primary, &[first, second], Duration::hours(6), now);
        assert_eq!(forecast.method, Some(ForecastMethod::WindowPace));
        assert_eq!(forecast.status, ForecastStatus::Sustainable);
        assert!(forecast.velocity_percent_per_hour.is_none());
        assert!(forecast.time_to_limit_seconds.is_none());
    }

    #[test]
    fn forecast_ignores_future_history_but_stops_at_invalid_observations() {
        let now = Utc::now();
        let primary = RateWindow::new(40.0);
        let mut history = vec![
            make_snapshot_at(now - Duration::hours(2), 20.0),
            make_snapshot_at(now - Duration::hours(1), 30.0),
            make_snapshot_at(now + Duration::hours(1), 95.0),
        ];
        let forecast = forecast_primary(&primary, &history, Duration::hours(6), now);
        assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 10.0, 0.01);
        assert_float_eq!(forecast.time_to_limit_seconds.unwrap(), 21_600.0, 0.01);
        assert_eq!(forecast.will_last_to_reset, None);

        history.extend([
            make_snapshot_at(now - Duration::minutes(10), f64::NAN),
            make_snapshot_at(now - Duration::minutes(5), -10.0),
        ]);
        let forecast = forecast_primary(&primary, &history, Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::InsufficientData);
        assert!(forecast.velocity_percent_per_hour.is_none());
        assert!(forecast.time_to_limit_seconds.is_none());
    }

    #[test]
    fn forecast_handles_invalid_exhausted_and_stale_current_usage() {
        let now = Utc::now();
        for used in [f64::NAN, f64::INFINITY, -1.0] {
            let forecast = forecast_primary(&RateWindow::new(used), &[], Duration::hours(6), now);
            assert_eq!(forecast.status, ForecastStatus::InsufficientData);
            assert!(forecast.time_to_limit_seconds.is_none());
        }
        let mut primary = RateWindow::new(105.0);
        let forecast = forecast_primary(&primary, &[], Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::LimitReached);
        assert_eq!(forecast.time_to_limit_seconds, Some(0.0));

        primary.resets_at = Some(now - Duration::seconds(1));
        let forecast = forecast_primary(&primary, &[], Duration::hours(6), now);
        assert_eq!(forecast.status, ForecastStatus::ResetPassed);
        assert!(forecast.time_to_limit_seconds.is_none());
    }

    #[test]
    fn historical_range_uses_elapsed_time_and_current_observation_once() {
        let now = DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Unequal intervals all consumed 10 percentage points per hour.
        let history = [
            make_snapshot_at(now - Duration::hours(4), 20.0),
            make_snapshot_at(now - Duration::hours(2), 40.0),
            make_snapshot_at(now - Duration::hours(1), 50.0),
        ];
        let window = RateWindow::new(60.0);
        let forecast = forecast_primary(&window, &history, Duration::hours(6), now);
        let range = forecast.historical_range.unwrap();
        assert_eq!(range.method, HistoricalRangeMethod::ObservedIntervalRange);
        assert_eq!(range.sample_count, 4);
        assert_float_eq!(range.observed_span_seconds, 14_400.0, 0.001);
        assert_float_eq!(range.velocity_lower_percent_per_hour, 10.0, 0.001);
        assert_float_eq!(range.velocity_upper_percent_per_hour, 10.0, 0.001);
        assert_float_eq!(range.time_to_limit_lower_seconds.unwrap(), 14_400.0, 0.001);
        assert_float_eq!(range.time_to_limit_upper_seconds.unwrap(), 14_400.0, 0.001);
        let serialized = serde_json::to_value(forecast).unwrap();
        assert_eq!(
            serialized["historicalRange"]["method"],
            "observedIntervalRange"
        );
        assert_eq!(serialized["historicalRange"]["sampleCount"], 4);
        assert_eq!(
            serde_json::from_value::<UsageForecast>(serialized).unwrap(),
            forecast
        );

        // Saving or reading the exact observation again does not add a sample.
        let mut repeated = history.to_vec();
        repeated.extend((0..10).map(|id| {
            let mut point = make_snapshot_at(now, 60.0);
            point.id = id;
            point
        }));
        assert_eq!(
            forecast_primary(&window, &repeated, Duration::hours(6), now),
            forecast
        );
        let summary = range.summary();
        assert!(summary.starts_with("Observed rate scenarios: 10.0–10.0"));
        assert!(summary.contains("4 observations spanning 4h 0m"));
        assert!(summary.contains("if those rates persist"));
    }

    #[test]
    fn historical_range_preserves_bursty_and_idle_rate_scenarios() {
        let now = Utc::now();
        let history = [
            make_snapshot_at(now - Duration::hours(3), 10.0),
            make_snapshot_at(now - Duration::hours(2), 10.0),
            make_snapshot_at(now - Duration::hours(1), 50.0),
            make_snapshot_at(now, 60.0),
        ];
        let forecast = forecast_primary(&RateWindow::new(60.0), &history, Duration::hours(6), now);
        let range = forecast.historical_range.unwrap();
        // A one-hour burst consumed 40 points; one whole interval was idle.
        assert_float_eq!(range.velocity_lower_percent_per_hour, 0.0, 0.001);
        assert_float_eq!(range.velocity_upper_percent_per_hour, 40.0, 0.001);
        assert_float_eq!(range.time_to_limit_lower_seconds.unwrap(), 3600.0, 0.001);
        assert!(range.time_to_limit_upper_seconds.is_none());
        assert!(range.summary().contains("idle rate, reset first"));

        let idle: Vec<_> = history
            .iter()
            .cloned()
            .map(|mut point| {
                point.primary_used_pct = Some(60.0);
                point
            })
            .collect();
        let range = forecast_primary(&RateWindow::new(60.0), &idle, Duration::hours(6), now)
            .historical_range
            .unwrap();
        assert_float_eq!(range.velocity_lower_percent_per_hour, 0.0, 0.001);
        assert_float_eq!(range.velocity_upper_percent_per_hour, 0.0, 0.001);
        assert!(range.time_to_limit_lower_seconds.is_none());
        assert!(range.time_to_limit_upper_seconds.is_none());
    }

    #[test]
    fn historical_range_never_predicts_depletion_at_or_after_reset() {
        let now = Utc::now();
        let history = [
            make_snapshot_at(now - Duration::hours(3), 10.0),
            make_snapshot_at(now - Duration::hours(2), 20.0),
            make_snapshot_at(now - Duration::hours(1), 50.0),
            make_snapshot_at(now, 60.0),
        ];
        let mut window = RateWindow::new(60.0);
        let range = forecast_primary(&window, &history, Duration::hours(6), now)
            .historical_range
            .unwrap();
        assert_float_eq!(range.time_to_limit_lower_seconds.unwrap(), 4800.0, 0.001);
        assert_float_eq!(range.time_to_limit_upper_seconds.unwrap(), 14_400.0, 0.001);

        window.resets_at = Some(now + Duration::hours(2));
        let range = forecast_primary(&window, &history, Duration::hours(6), now)
            .historical_range
            .unwrap();
        assert_float_eq!(range.time_to_limit_lower_seconds.unwrap(), 4800.0, 0.001);
        assert!(range.time_to_limit_upper_seconds.is_none());

        window.resets_at = Some(now + Duration::seconds(4800));
        let range = forecast_primary(&window, &history, Duration::hours(6), now)
            .historical_range
            .unwrap();
        assert!(range.time_to_limit_lower_seconds.is_none());
        assert!(range.time_to_limit_upper_seconds.is_none());
    }

    #[test]
    fn historical_range_is_absent_for_sparse_pace_and_closed_window_evidence() {
        let now = Utc::now();
        let history = [
            make_snapshot_at(now - Duration::hours(2), 20.0),
            make_snapshot_at(now - Duration::hours(1), 30.0),
            make_snapshot_at(now, 40.0),
        ];
        let window = RateWindow::new(40.0);
        let sparse = forecast_primary(&window, &history, Duration::hours(6), now);
        assert_eq!(sparse.method, Some(ForecastMethod::RecentHistory));
        assert!(sparse.historical_range.is_none());

        let mut window = weekly_window(40.0, 24, now);
        let pace = forecast_primary(&window, &[], Duration::hours(6), now);
        assert_eq!(pace.method, Some(ForecastMethod::WindowPace));
        assert!(pace.historical_range.is_none());

        let mut full = history.to_vec();
        full.insert(0, make_snapshot_at(now - Duration::hours(3), 10.0));
        window.used_percent = 100.0;
        let reached = forecast_primary(&window, &full, Duration::hours(6), now);
        assert_eq!(reached.status, ForecastStatus::LimitReached);
        assert!(reached.historical_range.is_none());
        window.resets_at = Some(now);
        let expired = forecast_primary(&window, &full, Duration::hours(6), now);
        assert_eq!(expired.status, ForecastStatus::ResetPassed);
        assert!(expired.historical_range.is_none());

        // Older serialized forecasts still deserialize without a range.
        let json = serde_json::to_value(sparse).unwrap();
        assert!(json.get("historicalRange").is_none());
        assert_eq!(
            serde_json::from_value::<UsageForecast>(json).unwrap(),
            sparse
        );
    }

    #[test]
    fn historical_range_uses_only_the_latest_continuous_segment() {
        let now = Utc::now();
        let history = [
            make_snapshot_at(now - Duration::hours(6), 10.0),
            make_snapshot_at(now - Duration::hours(5), 70.0),
            make_snapshot_at(now - Duration::hours(4), 90.0),
            make_snapshot_at(now - Duration::hours(3), 5.0),
            make_snapshot_at(now - Duration::hours(2), 10.0),
            make_snapshot_at(now - Duration::hours(1), 15.0),
            make_snapshot_at(now, 20.0),
        ];
        let range = forecast_primary(&RateWindow::new(20.0), &history, Duration::hours(8), now)
            .historical_range
            .unwrap();
        assert_eq!(range.sample_count, 4);
        assert_float_eq!(range.observed_span_seconds, 10_800.0, 0.001);
        assert_float_eq!(range.velocity_lower_percent_per_hour, 5.0, 0.001);
        assert_float_eq!(range.velocity_upper_percent_per_hour, 5.0, 0.001);

        // An intervening account, source, window or invalid reading cannot
        // reconnect older matching observations into a larger sample.
        let mut barriers = vec![history[4].clone(); 7];
        barriers[0].source = "other-source".to_string();
        barriers[1].account_email = Some("other@example.com".to_string());
        barriers[2].account_org = Some("other-organization".to_string());
        barriers[3].provider = Provider::Codex;
        barriers[4].primary_window_minutes = Some(30);
        barriers[5].primary_resets_at = Some(now - Duration::minutes(90));
        barriers[6].primary_used_pct = None;
        for barrier in barriers {
            let mut interrupted = history.clone();
            interrupted[4] = barrier;
            // Known window duration makes a changed allowance identifiable.
            for point in &mut interrupted {
                if point.primary_window_minutes.is_none() {
                    point.primary_window_minutes = Some(600);
                }
            }
            let mut window = RateWindow::new(20.0);
            window.window_minutes = Some(600);
            let forecast = forecast_primary(&window, &interrupted, Duration::hours(8), now);
            assert!(forecast.historical_range.is_none(), "{interrupted:?}");
        }
    }

    #[test]
    fn historical_ranges_keep_scoped_and_spending_observation_clocks_separate() {
        let now = Utc::now();
        let history = [
            additional_sample(additional_usage(now - Duration::hours(3), 10.0, 20.0), 1),
            additional_sample(additional_usage(now - Duration::hours(2), 10.0, 40.0), 2),
            additional_sample(additional_usage(now - Duration::hours(1), 30.0, 40.0), 3),
        ];
        let current = additional_usage(now, 40.0, 60.0);
        let result = forecast_additional_quotas(&current, &history, Duration::hours(6), now);
        let scoped = result.scoped_forecasts[0]
            .forecast
            .historical_range
            .unwrap();
        let spending = result
            .provider_cost_forecast
            .unwrap()
            .forecast
            .historical_range
            .unwrap();
        assert_eq!(scoped.sample_count, 4);
        assert_eq!(spending.sample_count, 4);
        assert_float_eq!(scoped.velocity_upper_percent_per_hour, 20.0, 0.001);
        assert_float_eq!(spending.velocity_upper_percent_per_hour, 10.0, 0.001);
        assert_float_eq!(scoped.time_to_limit_lower_seconds.unwrap(), 10_800.0, 0.001);
        assert_float_eq!(
            spending.time_to_limit_lower_seconds.unwrap(),
            25_200.0,
            0.001
        );
        assert!(scoped.time_to_limit_upper_seconds.is_none());
        assert!(spending.time_to_limit_upper_seconds.is_none());

        let mut repeated = history;
        let mut current = current;
        for sample in &mut repeated {
            let budget = sample.usage.usage.provider_cost.as_mut().unwrap();
            budget.updated_at = now - Duration::hours(4);
            budget.used = 60.0;
        }
        let budget = current.provider_cost.as_mut().unwrap();
        budget.updated_at = now - Duration::hours(4);
        let repeated = forecast_additional_quotas(&current, &repeated, Duration::hours(6), now);
        assert!(
            repeated.scoped_forecasts[0]
                .forecast
                .historical_range
                .is_some()
        );
        assert!(
            repeated
                .provider_cost_forecast
                .unwrap()
                .forecast
                .historical_range
                .is_none()
        );
    }

    #[test]
    fn repeated_reads_do_not_renew_historical_range_evidence() {
        let observed = Utc::now() - Duration::hours(24);
        let history = [
            make_snapshot_at(observed - Duration::hours(3), 10.0),
            make_snapshot_at(observed - Duration::hours(2), 20.0),
            make_snapshot_at(observed - Duration::hours(1), 30.0),
            make_snapshot_at(observed, 40.0),
        ];
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("claude", "test");
        payload.usage.primary = Some(RateWindow::new(40.0));
        payload.usage.updated_at = observed;
        let first = forecast_payload(&payload, Some(&history), &[], observed).unwrap();
        assert!(first.primary_forecast.unwrap().historical_range.is_some());
        let later = forecast_payload(
            &payload,
            Some(&history),
            &[],
            observed + Duration::hours(24),
        )
        .unwrap();
        assert_eq!(later.forecast_as_of, observed);
        assert_eq!(first.primary_forecast, later.primary_forecast);
    }

    #[test]
    fn rolling_origin_holdout_rates_can_exceed_the_historical_range() {
        let start = DateTime::parse_from_rfc3339("2026-12-10T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Three steady intervals, another steady one, then changed regimes.
        // Every next observation is held out from that origin's forecast.
        let history: Vec<_> = [0.0, 2.0, 4.0, 6.0, 8.0, 28.0, 29.0, 30.0, 31.0, 70.0]
            .into_iter()
            .zip(0_i64..)
            .map(|(used, hour)| make_snapshot_at(start + Duration::hours(hour), used))
            .collect();
        let mut inside = 0;
        let mut above = 0;
        let mut below = 0;
        for origin in 3..history.len() - 1 {
            let current = &history[origin];
            let window = RateWindow::new(current.primary_used_pct.unwrap());
            let forecast = forecast_primary(
                &window,
                &history[..=origin],
                Duration::hours(12),
                current.fetched_at,
            );
            // Even when future observations are available in the query input,
            // they must not leak into the forecast for this historical origin.
            assert_eq!(
                forecast,
                forecast_primary(&window, &history, Duration::hours(12), current.fetched_at)
            );
            let range = forecast.historical_range.unwrap();
            let next_rate =
                history[origin + 1].primary_used_pct.unwrap() - current.primary_used_pct.unwrap();
            if next_rate > range.velocity_upper_percent_per_hour {
                above += 1;
            } else if next_rate < range.velocity_lower_percent_per_hour {
                below += 1;
            } else {
                inside += 1;
            }
        }
        // This controlled holdout deliberately demonstrates non-coverage. An
        // observed envelope is useful scenario evidence, not calibrated odds.
        assert_eq!((inside, above, below), (3, 2, 1));
    }

    fn weekly_window(used: f64, hours_until_reset: i64, now: DateTime<Utc>) -> RateWindow {
        RateWindow {
            used_percent: used,
            window_minutes: Some(10_080),
            resets_at: Some(now + Duration::hours(hours_until_reset)),
            reset_description: None,
        }
    }

    #[test]
    fn pace_halfway_through_week() {
        let now = Utc::now();
        // 84h of 168h elapsed: a steady burn would be at 50%.
        let on_pace = UsagePace::of(&weekly_window(49.0, 84, now), now).unwrap();
        assert_eq!(on_pace.stage, PaceStage::OnTrack);
        assert_float_eq!(on_pace.expected_used_percent, 50.0, 0.01);
        assert_eq!(on_pace.summary(), "On pace · Lasts until reset");

        let ahead = UsagePace::of(&weekly_window(70.0, 84, now), now).unwrap();
        assert_eq!(ahead.stage, PaceStage::FarAhead);
        // 70% in 84h => 30% more takes 36h, before the 84h reset.
        assert_float_eq!(ahead.eta_seconds.unwrap(), 36.0 * 3600.0, 1.0);
        assert!(!ahead.will_last_to_reset);
        assert_eq!(ahead.summary(), "20% in deficit · Runs out in 1d 12h");

        let behind = UsagePace::of(&weekly_window(45.0, 84, now), now).unwrap();
        assert_eq!(behind.stage, PaceStage::SlightlyBehind);
        assert!(behind.summary().starts_with("5% in reserve"));
    }

    #[test]
    fn pace_edge_cases() {
        let now = Utc::now();
        let spent = UsagePace::of(&weekly_window(100.0, 10, now), now).unwrap();
        assert_eq!(spent.eta_seconds, Some(0.0));
        assert!(spent.summary().ends_with("Runs out now"));

        let idle = UsagePace::of(&weekly_window(0.0, 100, now), now).unwrap();
        assert!(idle.will_last_to_reset);

        // No reset time, no window length, past reset, or not yet started.
        let mut window = weekly_window(10.0, 10, now);
        window.resets_at = None;
        assert!(UsagePace::of(&window, now).is_none());
        let mut window = weekly_window(10.0, 10, now);
        window.window_minutes = None;
        assert!(UsagePace::of(&window, now).is_none());
        assert!(UsagePace::of(&weekly_window(10.0, -1, now), now).is_none());
        assert!(UsagePace::of(&weekly_window(10.0, 500, now), now).is_none());
        assert!(UsagePace::of(&weekly_window(f64::NAN, 10, now), now).is_none());
        assert!(UsagePace::of(&weekly_window(f64::INFINITY, 10, now), now).is_none());
        assert!(UsagePace::of(&weekly_window(-1.0, 10, now), now).is_none());
    }

    #[test]
    fn pace_stage_thresholds() {
        assert_eq!(PaceStage::for_delta(2.0), PaceStage::OnTrack);
        assert_eq!(PaceStage::for_delta(-2.0), PaceStage::OnTrack);
        assert_eq!(PaceStage::for_delta(5.0), PaceStage::SlightlyAhead);
        assert_eq!(PaceStage::for_delta(-10.0), PaceStage::Behind);
        assert_eq!(PaceStage::for_delta(13.0), PaceStage::FarAhead);
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration_secs(42.0 * 60.0), "42m");
        assert_eq!(format_duration_secs(18_720.0), "5h 12m");
        assert_eq!(format_duration_secs(273_600.0), "3d 4h");
        assert_eq!(format_duration_secs(-5.0), "0m");
    }

    fn additional_usage(at: DateTime<Utc>, scoped_used: f64, spent: f64) -> UsageSnapshot {
        UsageSnapshot {
            scoped: vec![ScopedWindow {
                label: "Opus".to_string(),
                kind: Some("weekly_scoped".to_string()),
                severity: Some("normal".to_string()),
                is_active: false,
                window: RateWindow::new(scoped_used),
            }],
            provider_cost: Some(ProviderCostSnapshot {
                used: spent,
                limit: 200.0,
                currency_code: "USD".to_string(),
                period: Some("Monthly".to_string()),
                resets_at: None,
                updated_at: at,
            }),
            updated_at: at,
            ..UsageSnapshot::empty()
        }
    }

    fn three_window_usage(
        at: DateTime<Utc>,
        now: DateTime<Utc>,
        [primary, secondary, tertiary]: [f64; 3],
    ) -> UsageSnapshot {
        let window = |used_percent, minutes, hours| RateWindow {
            used_percent,
            window_minutes: Some(minutes),
            resets_at: Some(now + Duration::hours(hours)),
            reset_description: None,
        };
        UsageSnapshot {
            primary: Some(window(primary, 300, 2)),
            secondary: Some(window(secondary, 10_080, 24)),
            tertiary: Some(window(tertiary, 43_200, 1)),
            updated_at: at,
            ..UsageSnapshot::empty()
        }
    }

    fn factory_forecasts(
        usage: &UsageSnapshot,
        history: &[UsageHistorySample],
        now: DateTime<Utc>,
    ) -> UsageForecasts {
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("factory", "api");
        payload.usage = usage.clone();
        let records: Vec<_> = history.iter().map(|sample| sample.record.clone()).collect();
        forecast_payload(&payload, Some(&records), history, now).unwrap()
    }

    #[test]
    fn ordinary_windows_forecast_independent_velocity_and_reset_horizons() {
        use crate::test_utils::make_test_provider_payload_minimal;

        let now = Utc::now();
        let samples = [
            additional_sample(
                three_window_usage(now - Duration::hours(2), now, [20.0, 10.0, 20.0]),
                1,
            ),
            additional_sample(
                three_window_usage(now - Duration::hours(1), now, [30.0, 50.0, 25.0]),
                2,
            ),
        ];
        let history: Vec<_> = samples.iter().map(|sample| sample.record.clone()).collect();
        let mut payload = make_test_provider_payload_minimal("factory", "api");
        payload.usage = three_window_usage(now, now, [40.0, 90.0, 30.0]);

        let result = forecast_payload(&payload, Some(&history), &samples, now).unwrap();
        let primary = result.primary_forecast.unwrap();
        let secondary = result.secondary_forecast.unwrap();
        let tertiary = result.tertiary_forecast.unwrap();
        assert_eq!(primary.status, ForecastStatus::Sustainable);
        assert_float_eq!(primary.velocity_percent_per_hour.unwrap(), 10.0, 0.01);
        assert_eq!(secondary.status, ForecastStatus::Exhausting);
        assert_eq!(secondary.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(secondary.velocity_percent_per_hour.unwrap(), 40.0, 0.01);
        assert_float_eq!(secondary.time_to_limit_seconds.unwrap(), 900.0, 0.01);
        assert_eq!(secondary.will_last_to_reset, Some(false));
        assert_eq!(tertiary.status, ForecastStatus::Sustainable);
        assert_float_eq!(tertiary.velocity_percent_per_hour.unwrap(), 5.0, 0.01);
        assert_eq!(tertiary.will_last_to_reset, Some(true));
        assert!(tertiary.time_to_limit_seconds.is_none());

        // A secondary rollover does not discard the tertiary window's history.
        payload.usage.secondary.as_mut().unwrap().resets_at = Some(now + Duration::days(7));
        let reset = forecast_payload(&payload, Some(&history), &samples, now).unwrap();
        assert_ne!(
            reset.secondary_forecast.unwrap().method,
            Some(ForecastMethod::RecentHistory)
        );
        assert_eq!(reset.tertiary_forecast, Some(tertiary));
    }

    #[test]
    fn ordinary_window_history_does_not_reconnect_across_missing_or_changed_quotas() {
        let now = Utc::now();
        let current = three_window_usage(now, now, [40.0, 90.0, 30.0]);
        let first = additional_sample(
            three_window_usage(now - Duration::hours(2), now, [20.0, 10.0, 20.0]),
            1,
        );
        for barrier in [
            "missing", "reset", "length", "invalid", "legacy", "identity",
        ] {
            let mut middle = additional_sample(
                three_window_usage(now - Duration::hours(1), now, [30.0, 50.0, 25.0]),
                2,
            );
            match barrier {
                "missing" => middle.usage.usage.secondary = None,
                "reset" => {
                    middle.usage.usage.secondary.as_mut().unwrap().resets_at =
                        Some(now + Duration::days(7));
                }
                "length" => {
                    middle
                        .usage
                        .usage
                        .secondary
                        .as_mut()
                        .unwrap()
                        .window_minutes = Some(1440);
                }
                "invalid" => {
                    middle.usage.usage.secondary.as_mut().unwrap().used_percent = f64::NAN;
                }
                "legacy" => middle.usage.complete = false,
                "identity" => {
                    middle.usage.usage.identity = Some(crate::core::models::ProviderIdentity {
                        account_email: Some("other@example.com".into()),
                        ..Default::default()
                    });
                }
                _ => unreachable!(),
            }
            let result = factory_forecasts(&current, &[first.clone(), middle], now);
            let secondary = result.secondary_forecast.unwrap();
            assert_ne!(
                secondary.method,
                Some(ForecastMethod::RecentHistory),
                "{barrier}"
            );
            assert!(secondary.velocity_percent_per_hour.is_none(), "{barrier}");
            if !matches!(barrier, "legacy" | "identity") {
                assert_eq!(
                    result.tertiary_forecast.unwrap().method,
                    Some(ForecastMethod::RecentHistory),
                    "{barrier} must not interrupt an independent quota"
                );
            }
        }
    }

    #[test]
    fn ordinary_window_forecasts_preserve_observation_time_and_unknowns() {
        let now = Utc::now();
        let previous = additional_sample(
            three_window_usage(now - Duration::hours(1), now, [30.0, 50.0, 25.0]),
            1,
        );
        let mut repeat = previous.clone();
        repeat.record.id = 2;
        repeat.record.fetched_at = now - Duration::minutes(30);
        let samples = [previous, repeat];
        let mut current = three_window_usage(now, now, [40.0, 90.0, 30.0]);
        let first = factory_forecasts(&current, &samples, now);
        let later = factory_forecasts(&current, &samples, now + Duration::hours(48));
        assert_eq!(first.forecast_as_of, current.updated_at);
        assert_eq!(first.forecast_as_of, later.forecast_as_of);
        assert_eq!(first.primary_forecast, later.primary_forecast);
        assert_eq!(first.secondary_forecast, later.secondary_forecast);
        assert_eq!(first.tertiary_forecast, later.tertiary_forecast);
        assert_float_eq!(
            first
                .secondary_forecast
                .unwrap()
                .velocity_percent_per_hour
                .unwrap(),
            40.0,
            0.01
        );

        current.updated_at = now + Duration::minutes(1);
        let future = factory_forecasts(&current, &samples, now);
        for forecast in [
            future.primary_forecast,
            future.secondary_forecast,
            future.tertiary_forecast,
        ] {
            assert_eq!(forecast, Some(insufficient_forecast()));
        }
        current.updated_at = now;
        current.secondary = None;
        current.tertiary.as_mut().unwrap().used_percent = f64::INFINITY;
        let unknown = factory_forecasts(&current, &samples, now);
        assert!(unknown.secondary_forecast.is_none());
        assert_eq!(unknown.tertiary_forecast, Some(insufficient_forecast()));
    }

    #[test]
    fn primary_forecast_uses_only_evidence_available_at_the_observation() {
        let observed = Utc::now() - Duration::hours(24);
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("claude", "test");
        payload.usage.updated_at = observed;
        payload.usage.primary = Some(RateWindow::new(50.0));
        let history = [
            make_snapshot_at(observed - Duration::hours(2), 10.0),
            make_snapshot_at(observed - Duration::hours(1), 30.0),
            make_snapshot_at(observed + Duration::minutes(1), 99.0),
        ];
        let at_observation = forecast_payload(&payload, Some(&history), &[], observed).unwrap();
        let delayed = forecast_payload(
            &payload,
            Some(&history),
            &[],
            observed + Duration::hours(24),
        )
        .unwrap();
        assert_eq!(delayed.forecast_as_of, observed);
        assert_eq!(at_observation.primary_forecast, delayed.primary_forecast);
        let primary = delayed.primary_forecast.unwrap();
        assert_eq!(primary.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(primary.velocity_percent_per_hour.unwrap(), 20.0, 0.01);
        assert_float_eq!(primary.time_to_limit_seconds.unwrap(), 9_000.0, 0.01);
    }

    #[test]
    fn repeated_primary_observations_do_not_reweight_velocity() {
        let observed = Utc::now();
        let history = [
            make_snapshot_at(observed - Duration::hours(2), 10.0),
            make_snapshot_at(observed - Duration::hours(1), 60.0),
            make_snapshot_at(observed, 70.0),
        ];
        let primary = RateWindow::new(70.0);
        let expected = forecast_primary(&primary, &history, Duration::hours(6), observed);
        assert_float_eq!(expected.velocity_percent_per_hour.unwrap(), 30.0, 0.01);
        let mut repeated = history.to_vec();
        for id in 1..=20 {
            let mut repeat = history[0].clone();
            repeat.id = id;
            repeated.push(repeat);
        }
        repeated.reverse();
        assert_eq!(
            forecast_primary(&primary, &repeated, Duration::hours(6), observed),
            expected
        );

        // A later correction replaces the prior value at that exact timestamp.
        let mut original = history[0].clone();
        original.id = -1;
        original.primary_used_pct = Some(0.0);
        repeated.push(original);
        assert_eq!(
            forecast_primary(&primary, &repeated, Duration::hours(6), observed),
            expected
        );
    }

    #[test]
    fn primary_history_stops_at_missing_invalid_or_changed_allowances() {
        let now = Utc::now();
        let window = RateWindow {
            used_percent: 80.0,
            window_minutes: Some(300),
            resets_at: Some(now + Duration::hours(1)),
            reset_description: None,
        };
        let sample = |at, used| {
            let mut row = make_snapshot_at(at, used);
            row.primary_window_minutes = window.window_minutes;
            row.primary_resets_at = window.resets_at;
            row
        };
        let first = sample(now - Duration::hours(2), 20.0);
        let current = sample(now, 80.0);
        for kind in ["missing", "invalid", "negative", "window", "reset"] {
            let mut barrier = sample(now - Duration::hours(1), 50.0);
            match kind {
                "missing" => barrier.primary_used_pct = None,
                "invalid" => barrier.primary_used_pct = Some(f64::NAN),
                "negative" => barrier.primary_used_pct = Some(-1.0),
                "window" => barrier.primary_window_minutes = Some(1440),
                "reset" => barrier.primary_resets_at = Some(now + Duration::days(2)),
                _ => unreachable!(),
            }
            let history = [current.clone(), first.clone(), barrier.clone()];
            let forecast = forecast_primary(&window, &history, Duration::hours(6), now);
            assert_ne!(
                forecast.method,
                Some(ForecastMethod::RecentHistory),
                "{kind}"
            );
            assert!(forecast.velocity_percent_per_hour.is_none(), "{kind}");
            assert!(
                calculate_velocity(&history, Duration::hours(6)).is_none(),
                "{kind}"
            );
            assert!(
                smoothed_velocity(&history, Duration::hours(6), 0.5).is_none(),
                "{kind}"
            );

            // Fresh evidence after the barrier starts a new measured segment.
            let resumed = [
                first.clone(),
                barrier,
                sample(now - Duration::minutes(30), 60.0),
            ];
            let forecast = forecast_primary(&window, &resumed, Duration::hours(6), now);
            assert_eq!(
                forecast.method,
                Some(ForecastMethod::RecentHistory),
                "{kind}"
            );
            assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 40.0, 0.01);
        }
    }

    #[test]
    fn summary_slot_forecasts_require_stable_provider_semantics() {
        let now = Utc::now();
        let usage = three_window_usage(now, now, [40.0, 90.0, 30.0]);
        let history = [additional_sample(
            three_window_usage(now - Duration::hours(1), now, [30.0, 50.0, 25.0]),
            1,
        )];
        for provider in [
            "claude", "codex", "opencode", "factory", "kimi", "zai", "gemini", "copilot",
            "minimax", "cursor", "vertexai",
        ] {
            let secondary =
                forecast_account_secondary(provider, &usage, &history, Duration::hours(6), now);
            assert_eq!(
                secondary.is_some(),
                matches!(
                    provider,
                    "claude"
                        | "codex"
                        | "opencode"
                        | "factory"
                        | "kimi"
                        | "zai"
                        | "gemini"
                        | "copilot"
                        | "minimax"
                ),
                "{provider}"
            );
            let tertiary =
                forecast_account_tertiary(provider, &usage, &history, Duration::hours(6), now);
            assert_eq!(
                tertiary.is_some(),
                matches!(provider, "factory" | "opencode" | "zai" | "gemini"),
                "{provider}"
            );
        }
    }

    fn model_summary_usage(
        at: DateTime<Utc>,
        reset: DateTime<Utc>,
        entries: &[(&str, &str, f64)],
        slots: [Option<usize>; 3],
    ) -> UsageSnapshot {
        let scoped: Vec<_> = entries
            .iter()
            .map(|(label, kind, used)| ScopedWindow {
                label: (*label).into(),
                kind: Some((*kind).into()),
                severity: None,
                is_active: false,
                window: RateWindow {
                    resets_at: Some(reset),
                    ..RateWindow::new(*used)
                },
            })
            .collect();
        UsageSnapshot {
            primary: slots[0].map(|index| scoped[index].window.clone()),
            secondary: slots[1].map(|index| scoped[index].window.clone()),
            tertiary: slots[2].map(|index| scoped[index].window.clone()),
            scoped,
            updated_at: at,
            ..UsageSnapshot::empty()
        }
    }

    #[test]
    fn gemini_family_forecasts_follow_the_selected_model_not_the_maximum_series() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let observation = |at, values: [f64; 6], selected| {
            model_summary_usage(
                at,
                reset,
                &[
                    ("gemini-2.5-pro", "requests", values[0]),
                    ("gemini-3-pro", "requests", values[1]),
                    ("gemini-2.5-flash", "requests", values[2]),
                    ("gemini-3-flash", "requests", values[3]),
                    ("gemini-2.5-flash-lite", "requests", values[4]),
                    ("gemini-3-flash-lite", "requests", values[5]),
                ],
                selected,
            )
        };
        let mut history = [
            additional_sample(
                observation(
                    now - Duration::hours(2),
                    [40.0, 10.0, 20.0, 10.0, 50.0, 10.0],
                    [Some(0), Some(2), Some(4)],
                ),
                1,
            ),
            additional_sample(
                observation(
                    now - Duration::hours(1),
                    [50.0, 30.0, 30.0, 40.0, 55.0, 20.0],
                    [Some(0), Some(3), Some(4)],
                ),
                2,
            ),
        ];
        for sample in &mut history {
            sample.record.provider = Provider::Gemini;
            sample.record.source = "oauth".into();
        }
        let records: Vec<_> = history.iter().map(|sample| sample.record.clone()).collect();
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("gemini", "oauth");
        payload.usage = observation(
            now,
            [55.0, 70.0, 35.0, 60.0, 58.0, 80.0],
            [Some(1), Some(3), Some(5)],
        );
        let result = forecast_payload(&payload, Some(&records), &history, now).unwrap();
        for (forecast, velocity) in [
            (result.primary_forecast, 30.0),
            (result.secondary_forecast, 25.0),
            (result.tertiary_forecast, 35.0),
        ] {
            let forecast = forecast.unwrap();
            assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
            assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), velocity, 0.01);
        }
        assert_eq!(result.scoped_forecasts.len(), 6);
        assert_eq!(
            result.scoped_forecasts[1].forecast,
            result.primary_forecast.unwrap()
        );

        // A tied family summary does not choose one model's history arbitrarily.
        payload.usage.scoped[0].window = payload.usage.primary.clone().unwrap();
        let tied = forecast_payload(&payload, Some(&records), &history, now).unwrap();
        assert_eq!(tied.primary_forecast, Some(insufficient_forecast()));
        assert!(
            tied.scoped_forecasts
                .iter()
                .all(|scope| scope.forecast.method == Some(ForecastMethod::RecentHistory))
        );
        // A legacy summary with no named evidence cannot reuse the scalar series.
        payload.usage.scoped.clear();
        let legacy = forecast_payload(&payload, Some(&records), &history, now).unwrap();
        assert_eq!(legacy.primary_forecast, Some(insufficient_forecast()));
    }

    #[test]
    fn copilot_primary_forecasts_do_not_join_request_and_credit_allowances() {
        let now = Utc::now();
        let reset = now + Duration::days(2);
        let usage = |at, name, kind, used| {
            model_summary_usage(at, reset, &[(name, kind, used)], [Some(0), None, None])
        };
        let old = additional_sample(
            usage(
                now - Duration::hours(2),
                "Premium requests",
                "premium_interactions",
                10.0,
            ),
            1,
        );
        let changed = additional_sample(
            usage(
                now - Duration::hours(1),
                "Premium AI credits",
                "premium_models",
                50.0,
            ),
            2,
        );
        let history = [old, changed];
        let records: Vec<_> = history.iter().map(|sample| sample.record.clone()).collect();
        let current = usage(now, "Premium AI credits", "premium_models", 60.0);
        let forecast = forecast_account_primary(
            "copilot",
            &current,
            &records,
            &history,
            Duration::hours(6),
            now,
        )
        .unwrap();
        assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 10.0, 0.01);

        // Returning to requests cannot reconnect the history from before credits.
        let returned = usage(now, "Premium requests", "premium_interactions", 70.0);
        assert_eq!(
            forecast_account_primary(
                "copilot",
                &returned,
                &records,
                &history,
                Duration::hours(6),
                now
            ),
            Some(insufficient_forecast())
        );
    }

    #[test]
    fn minimax_model_forecasts_survive_promotion_without_mixing_summary_history() {
        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let usage = |at, first, second, selected| {
            model_summary_usage(
                at,
                reset,
                &[
                    ("MiniMax-M2.5 (interval)", "minimax_interval", first),
                    ("MiniMax-M2.7 (interval)", "minimax_interval", second),
                ],
                [Some(selected), None, None],
            )
        };
        let mut history = [additional_sample(
            usage(now - Duration::hours(1), 50.0, 20.0, 0),
            1,
        )];
        history[0].record.provider = Provider::MiniMax;
        let records: Vec<_> = history.iter().map(|sample| sample.record.clone()).collect();
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("minimax", "api");
        payload.usage = usage(now, 55.0, 80.0, 1);
        let forecasts = forecast_payload(&payload, Some(&records), &history, now).unwrap();
        assert_eq!(forecasts.primary_forecast, Some(insufficient_forecast()));
        let model = &forecasts.scoped_forecasts[1];
        assert_eq!(model.scope.label, "MiniMax-M2.7 (interval)");
        assert_float_eq!(
            model.forecast.velocity_percent_per_hour.unwrap(),
            60.0,
            0.01
        );
        assert_float_eq!(model.forecast.time_to_limit_seconds.unwrap(), 1200.0, 0.01);

        // Older captures have no promoted-model identity; do not guess it back.
        payload.usage.scoped.clear();
        let legacy = forecast_payload(&payload, Some(&records), &history, now).unwrap();
        assert_eq!(legacy.primary_forecast, Some(insufficient_forecast()));
    }

    #[test]
    fn minimax_general_quota_forecasts_require_its_named_observations() {
        let now = Utc::now();
        let current = model_summary_usage(
            now,
            now + Duration::hours(2),
            &[
                ("general (interval)", "minimax_interval", 70.0),
                ("general (weekly)", "minimax_weekly", 60.0),
            ],
            [Some(0), Some(1), None],
        );
        let mut previous = current.clone();
        previous.updated_at -= Duration::hours(1);
        previous.scoped[0].window.used_percent = 40.0;
        previous.scoped[1].window.used_percent = 50.0;
        previous.primary = Some(previous.scoped[0].window.clone());
        previous.secondary = Some(previous.scoped[1].window.clone());
        let mut history = [additional_sample(previous, 1)];
        let records = [history[0].record.clone()];
        let primary = forecast_account_primary(
            "minimax",
            &current,
            &records,
            &history,
            Duration::hours(6),
            now,
        )
        .unwrap();
        assert_float_eq!(primary.velocity_percent_per_hour.unwrap(), 30.0, 0.01);
        let secondary =
            forecast_account_secondary("minimax", &current, &history, Duration::hours(6), now)
                .unwrap();
        assert_float_eq!(secondary.velocity_percent_per_hour.unwrap(), 10.0, 0.01);

        // Pre-preservation records cannot establish which model was promoted.
        history[0].usage.usage.scoped.clear();
        assert_eq!(
            forecast_account_primary(
                "minimax",
                &current,
                &records,
                &history,
                Duration::hours(6),
                now
            ),
            Some(insufficient_forecast())
        );
        assert_eq!(
            forecast_account_secondary("minimax", &current, &history, Duration::hours(6), now),
            Some(insufficient_forecast())
        );
    }

    #[test]
    fn kimi_zai_and_opencode_forecast_their_independent_short_and_monthly_limits() {
        let now = Utc::now();
        for (provider, secondary_minutes, monthly) in [
            ("kimi", 300, false),
            ("zai", 10_080, true),
            ("opencode", 10_080, true),
        ] {
            let mut current = three_window_usage(now, now, [30.0, 90.0, 85.0]);
            current.secondary.as_mut().unwrap().window_minutes = Some(secondary_minutes);
            current.secondary.as_mut().unwrap().resets_at = Some(now + Duration::hours(1));
            current.tertiary.as_mut().unwrap().window_minutes = None;
            current.tertiary.as_mut().unwrap().resets_at = Some(now + Duration::days(12));
            let mut previous = current.clone();
            previous.updated_at -= Duration::hours(1);
            previous.secondary.as_mut().unwrap().used_percent = 50.0;
            previous.tertiary.as_mut().unwrap().used_percent = 70.0;
            let history = [additional_sample(previous, 1)];
            let secondary =
                forecast_account_secondary(provider, &current, &history, Duration::hours(6), now)
                    .unwrap();
            assert_eq!(secondary.method, Some(ForecastMethod::RecentHistory));
            assert_float_eq!(secondary.time_to_limit_seconds.unwrap(), 900.0, 0.01);
            let tertiary =
                forecast_account_tertiary(provider, &current, &history, Duration::hours(6), now);
            assert_eq!(tertiary.is_some(), monthly);
            if let Some(tertiary) = tertiary {
                assert_eq!(tertiary.method, Some(ForecastMethod::RecentHistory));
                assert_float_eq!(tertiary.time_to_limit_seconds.unwrap(), 3600.0, 0.01);
                assert_eq!(
                    forecast_account_tertiary(provider, &current, &[], Duration::hours(6), now),
                    Some(insufficient_forecast())
                );
                current.tertiary.as_mut().unwrap().resets_at = Some(now + Duration::days(42));
                assert_eq!(
                    forecast_account_tertiary(
                        provider,
                        &current,
                        &history,
                        Duration::hours(6),
                        now
                    ),
                    Some(insufficient_forecast())
                );
            }
        }
    }

    #[test]
    fn claude_tertiary_uses_named_scopes_without_mixing_switched_models() {
        let now = Utc::now();
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("claude", "oauth");
        payload.usage = additional_usage(now, 50.0, 20.0);
        payload.usage.provider_cost = None;
        payload.usage.scoped[0].label = "Sonnet".into();
        payload.usage.scoped[0].window.resets_at = Some(now + Duration::days(2));
        payload.usage.tertiary = Some(payload.usage.scoped[0].window.clone());
        let mut first = payload.usage.clone();
        first.updated_at -= Duration::hours(2);
        first.scoped[0].window.used_percent = 10.0;
        first.tertiary = Some(first.scoped[0].window.clone());
        let mut middle = first.clone();
        middle.updated_at += Duration::hours(1);
        middle.scoped[0].label = "Opus".into();
        middle.scoped[0].window.used_percent = 30.0;
        middle.tertiary = Some(middle.scoped[0].window.clone());
        let mut history = [additional_sample(first, 1), additional_sample(middle, 2)];
        for sample in &mut history {
            sample.record.provider = Provider::Claude;
            sample.record.source = "oauth".into();
        }

        let forecast = forecast_payload(&payload, None, &history, now).unwrap();
        assert!(forecast.tertiary_forecast.is_none());
        assert_eq!(forecast.scoped_forecasts.len(), 1);
        let scoped = &forecast.scoped_forecasts[0];
        assert_eq!(scoped.scope.label, "Sonnet");
        assert_eq!(scoped.sample_count, 1);
        assert_eq!(scoped.forecast.status, ForecastStatus::InsufficientData);
        assert_eq!(
            scoped.reason,
            Some(AdditionalForecastReason::InsufficientHistory)
        );
        assert!(scoped.forecast.velocity_percent_per_hour.is_none());
    }

    #[test]
    fn primary_forecasts_reject_future_observations_with_or_without_history() {
        use crate::test_utils::make_test_provider_payload_minimal;

        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let mut payload = make_test_provider_payload_minimal("claude", "test");
        payload.usage.updated_at = now + Duration::minutes(10);
        payload.usage.primary = Some(RateWindow {
            used_percent: 50.0,
            window_minutes: Some(300),
            resets_at: Some(reset),
            reset_description: None,
        });
        let history = [
            make_snapshot_at(now - Duration::hours(1), 20.0),
            make_snapshot_at(now, 50.0),
        ];
        for samples in [None, Some(history.as_slice())] {
            let forecast = forecast_payload(&payload, samples, &[], now).unwrap();
            assert_eq!(forecast.forecast_as_of, payload.usage.updated_at);
            let primary = forecast.primary_forecast.unwrap();
            assert_eq!(primary.status, ForecastStatus::InsufficientData);
            assert!(primary.method.is_none());
            assert!(primary.velocity_percent_per_hour.is_none());
            assert!(primary.time_to_limit_seconds.is_none());
            assert!(primary.will_last_to_reset.is_none());
        }

        // The same observation is usable once its timestamp has been reached.
        payload.usage.updated_at = now;
        let pace = forecast_payload(&payload, None, &[], now).unwrap();
        assert_eq!(
            pace.primary_forecast.unwrap().method,
            Some(ForecastMethod::WindowPace)
        );
        let recent = forecast_payload(&payload, Some(&history), &[], now).unwrap();
        assert_eq!(
            recent.primary_forecast.unwrap().method,
            Some(ForecastMethod::RecentHistory)
        );
    }

    #[test]
    fn anonymous_credential_scopes_forecast_without_borrowing_other_keys() {
        use crate::storage::SnapshotTrigger;

        let store = HistoryStore::open_in_memory().unwrap();
        let now = Utc::now();
        let mut current = crate::test_utils::make_test_provider_payload_minimal("factory", "api");
        current.account = None;
        current.observation_scope = Some("a".repeat(64));
        current.usage = UsageSnapshot {
            primary: Some(RateWindow::new(10.0)),
            updated_at: now - Duration::hours(1),
            ..UsageSnapshot::empty()
        };
        store
            .record_fetch(&current, SnapshotTrigger::Periodic, None, None)
            .unwrap();
        let mut other = current.clone();
        other.observation_scope = Some("b".repeat(64));
        other.usage.primary.as_mut().unwrap().used_percent = 99.0;
        store
            .record_fetch(&other, SnapshotTrigger::Periodic, None, None)
            .unwrap();
        current.usage.updated_at = now;
        current.usage.primary.as_mut().unwrap().used_percent = 35.0;
        store
            .record_fetch(&current, SnapshotTrigger::Periodic, None, None)
            .unwrap();

        // MCP's live forecast path has no explicit saved-account selector.
        let forecast = forecast_from_store(&current, Some(&store), None, now).unwrap();
        assert!(forecast.history_error.is_none());
        let primary = forecast.primary_forecast.unwrap();
        assert_eq!(primary.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(primary.velocity_percent_per_hour.unwrap(), 25.0, 0.01);
    }

    #[test]
    fn delayed_forecasts_load_history_before_the_provider_observation() {
        use crate::storage::SnapshotTrigger;

        let store = HistoryStore::open_in_memory().unwrap();
        let observed = Utc::now() - Duration::hours(24);
        let mut current = crate::test_utils::make_test_provider_payload_minimal("factory", "api");
        current.usage =
            three_window_usage(observed - Duration::hours(1), observed, [10.0, 20.0, 30.0]);
        store
            .record_fetch(&current, SnapshotTrigger::Periodic, Some("personal"), None)
            .unwrap();
        current.usage = three_window_usage(observed, observed, [30.0, 50.0, 70.0]);
        store
            .record_fetch(&current, SnapshotTrigger::Periodic, Some("personal"), None)
            .unwrap();

        let at_observation =
            forecast_from_store(&current, Some(&store), Some("token:personal"), observed).unwrap();
        let delayed = forecast_from_store(
            &current,
            Some(&store),
            Some("token:personal"),
            observed + Duration::hours(24),
        )
        .unwrap();
        assert!(delayed.history_error.is_none());
        assert_eq!(delayed.forecast_as_of, observed);
        assert_eq!(
            serde_json::to_value(at_observation).unwrap(),
            serde_json::to_value(&delayed).unwrap()
        );
        for (forecast, velocity) in [
            (delayed.primary_forecast, 20.0),
            (delayed.secondary_forecast, 30.0),
            (delayed.tertiary_forecast, 40.0),
        ] {
            let forecast = forecast.unwrap();
            assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
            assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), velocity, 0.01);
        }
    }

    #[test]
    fn shared_forecasts_keep_exact_token_histories_and_report_ambiguous_labels() {
        use crate::storage::SnapshotTrigger;
        use crate::test_utils::make_test_provider_payload_minimal;

        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&dir.path().join("history.db")).unwrap();
        let now = Utc::now();
        let mut current = make_test_provider_payload_minimal("factory", "api");
        current.account = Some("shared".to_string());
        current.usage = additional_usage(now - Duration::hours(1), 10.0, 20.0);
        current.usage.primary = Some(RateWindow::new(10.0));
        current.usage.secondary = Some(RateWindow::new(10.0));
        current.usage.tertiary = Some(RateWindow::new(70.0));
        store
            .record_fetch(&current, SnapshotTrigger::Manual, Some("personal"), None)
            .unwrap();
        let mut other = current.clone();
        other.usage.primary = Some(RateWindow::new(70.0));
        other.usage.secondary = Some(RateWindow::new(80.0));
        other.usage.tertiary = Some(RateWindow::new(99.0));
        other.usage.scoped[0].window.used_percent = 70.0;
        other.usage.provider_cost.as_mut().unwrap().used = 180.0;
        store
            .record_fetch(&other, SnapshotTrigger::Manual, Some("team"), None)
            .unwrap();
        current.usage = additional_usage(now, 30.0, 40.0);
        current.usage.primary = Some(RateWindow::new(30.0));
        current.usage.secondary = Some(RateWindow::new(30.0));
        current.usage.tertiary = Some(RateWindow::new(80.0));
        store
            .record_fetch(&current, SnapshotTrigger::Manual, Some("personal"), None)
            .unwrap();

        let forecast =
            forecast_from_store(&current, Some(&store), Some("token:personal"), now).unwrap();
        assert!(forecast.history_error.is_none());
        let primary = forecast.primary_forecast.unwrap();
        assert_eq!(primary.status, ForecastStatus::Exhausting);
        assert_float_eq!(primary.velocity_percent_per_hour.unwrap(), 20.0, 0.01);
        assert_float_eq!(primary.time_to_limit_seconds.unwrap(), 12_600.0, 0.01);
        for (window, velocity) in [
            (forecast.secondary_forecast, 20.0),
            (forecast.tertiary_forecast, 10.0),
        ] {
            assert_float_eq!(
                window.unwrap().velocity_percent_per_hour.unwrap(),
                velocity,
                0.01
            );
        }
        assert_eq!(forecast.scoped_forecasts[0].sample_count, 2);
        assert_float_eq!(
            forecast.scoped_forecasts[0]
                .forecast
                .velocity_percent_per_hour
                .unwrap(),
            20.0,
            0.01
        );
        let cost = forecast.provider_cost_forecast.unwrap();
        assert_float_eq!(cost.velocity_units_per_hour.unwrap(), 20.0, 0.01);
        assert_eq!(cost.forecast_as_of, now);

        let ambiguous = forecast_from_store(&current, Some(&store), None, now).unwrap();
        assert!(ambiguous.history_error.unwrap().contains("ambiguous"));
        assert_eq!(ambiguous.scoped_forecasts[0].sample_count, 1);
        for window in [
            ambiguous.primary_forecast,
            ambiguous.secondary_forecast,
            ambiguous.tertiary_forecast,
        ] {
            assert!(window.unwrap().velocity_percent_per_hour.is_none());
        }

        current.cache = Some(crate::core::models::UsageCacheInfo {
            cached_at: now,
            age_seconds: 0,
            stale: false,
            reason: "offline".to_string(),
            fetch_error: None,
        });
        assert!(forecast_from_store(&current, Some(&store), None, now).is_none());
    }

    fn identified_forecast_payload(at: DateTime<Utc>, used: f64) -> ProviderPayload {
        let mut payload = crate::test_utils::make_test_provider_payload_minimal("factory", "api");
        payload.usage = additional_usage(at, used, used * 2.0);
        payload.usage.primary = Some(RateWindow::new(used));
        payload.usage.secondary = Some(RateWindow::new(used));
        payload.usage.tertiary = Some(RateWindow::new(used));
        payload.usage.identity = Some(crate::core::models::ProviderIdentity {
            account_email: Some("work@example.com".into()),
            account_organization: Some("work-organization".into()),
            ..Default::default()
        });
        payload
    }

    #[test]
    fn unpersisted_observations_require_current_source_and_identity_for_every_forecast() {
        use crate::storage::SnapshotTrigger;

        let now = Utc::now();
        let store = HistoryStore::open_in_memory().unwrap();
        for (hours_ago, used) in [(3, 10.0), (2, 20.0), (1, 30.0)] {
            let previous = identified_forecast_payload(now - Duration::hours(hours_ago), used);
            store
                .record_fetch(&previous, SnapshotTrigger::Manual, Some("work"), None)
                .unwrap();
        }
        // The newest observation is deliberately absent from storage, as when
        // a write fails but the existing history can still be read.
        let current = identified_forecast_payload(now, 40.0);
        let unchanged =
            forecast_from_store(&current, Some(&store), Some("token:work"), now).unwrap();
        for forecast in [
            unchanged.primary_forecast.unwrap(),
            unchanged.secondary_forecast.unwrap(),
            unchanged.tertiary_forecast.unwrap(),
            unchanged.scoped_forecasts[0].forecast,
            unchanged.provider_cost_forecast.unwrap().forecast,
        ] {
            assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
            assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 10.0, 0.01);
            assert_eq!(forecast.historical_range.unwrap().sample_count, 4);
        }

        for change in ["source", "email", "organization", "missing identity"] {
            let mut changed = current.clone();
            match change {
                "source" => changed.source = "web".into(),
                "email" => {
                    changed.usage.identity.as_mut().unwrap().account_email =
                        Some("other@example.com".into());
                }
                "organization" => {
                    changed
                        .usage
                        .identity
                        .as_mut()
                        .unwrap()
                        .account_organization = Some("other-organization".into());
                }
                "missing identity" => changed.usage.identity = None,
                _ => unreachable!(),
            }
            let result =
                forecast_from_store(&changed, Some(&store), Some("token:work"), now).unwrap();
            for forecast in [
                result.primary_forecast.unwrap(),
                result.secondary_forecast.unwrap(),
                result.tertiary_forecast.unwrap(),
                result.scoped_forecasts[0].forecast,
                result.provider_cost_forecast.unwrap().forecast,
            ] {
                assert_eq!(forecast.method, None, "{change}");
                assert!(forecast.velocity_percent_per_hour.is_none(), "{change}");
                assert!(forecast.historical_range.is_none(), "{change}");
            }
        }
    }

    #[test]
    fn returning_to_a_source_or_identity_does_not_reconnect_earlier_history() {
        use crate::storage::SnapshotTrigger;

        let now = Utc::now();
        for change in ["source", "identity"] {
            let store = HistoryStore::open_in_memory().unwrap();
            for (hours_ago, used) in [(5, 10.0), (4, 20.0), (3, 30.0), (2, 40.0), (1, 50.0)] {
                let mut previous =
                    identified_forecast_payload(now - Duration::hours(hours_ago), used);
                if hours_ago == 2 {
                    if change == "source" {
                        previous.source = "web".into();
                    } else {
                        previous.usage.identity.as_mut().unwrap().account_email =
                            Some("other@example.com".into());
                    }
                }
                store
                    .record_fetch(&previous, SnapshotTrigger::Manual, Some("work"), None)
                    .unwrap();
            }
            let current = identified_forecast_payload(now, 60.0);
            let result =
                forecast_from_store(&current, Some(&store), Some("token:work"), now).unwrap();
            assert_eq!(result.scoped_forecasts[0].sample_count, 2, "{change}");
            assert_eq!(
                result.provider_cost_forecast.as_ref().unwrap().sample_count,
                2,
                "{change}"
            );
            for forecast in [
                result.primary_forecast.unwrap(),
                result.secondary_forecast.unwrap(),
                result.tertiary_forecast.unwrap(),
                result.scoped_forecasts[0].forecast,
                result.provider_cost_forecast.unwrap().forecast,
            ] {
                assert_eq!(forecast.method, Some(ForecastMethod::RecentHistory));
                assert_float_eq!(forecast.velocity_percent_per_hour.unwrap(), 10.0, 0.01);
                assert!(forecast.historical_range.is_none(), "{change}");
            }
        }
    }

    #[test]
    fn forecast_summaries_explain_evidence_and_all_outcomes() {
        let mut forecast = UsageForecast {
            status: ForecastStatus::Exhausting,
            method: Some(ForecastMethod::RecentHistory),
            velocity_percent_per_hour: Some(20.0),
            time_to_limit_seconds: Some(6300.0),
            will_last_to_reset: Some(false),
            historical_range: None,
        };
        assert_eq!(
            forecast.summary(),
            "~1h 45m until limit before reset (recent history)"
        );
        forecast.status = ForecastStatus::Sustainable;
        forecast.method = Some(ForecastMethod::WindowPace);
        assert_eq!(forecast.summary(), "Sustainable until reset (window pace)");
        forecast.status = ForecastStatus::LimitReached;
        forecast.method = Some(ForecastMethod::CurrentUsage);
        assert_eq!(forecast.summary(), "Limit reached");
        forecast.status = ForecastStatus::ResetPassed;
        assert_eq!(forecast.summary(), "Reset passed; refresh usage");
        forecast.status = ForecastStatus::InsufficientData;
        forecast.method = None;
        assert_eq!(forecast.summary(), "Insufficient data");
    }

    fn additional_sample(usage: UsageSnapshot, id: i64) -> UsageHistorySample {
        let mut record = make_snapshot_at(usage.updated_at, 0.0);
        record.id = id;
        record.provider = Provider::Factory;
        record.source = "api".into();
        record.primary_used_pct = usage.primary.as_ref().map(|window| window.used_percent);
        record.primary_window_minutes = usage
            .primary
            .as_ref()
            .and_then(|window| window.window_minutes);
        record.primary_resets_at = usage.primary.as_ref().and_then(|window| window.resets_at);
        record.account_email = usage
            .identity
            .as_ref()
            .and_then(|id| id.account_email.clone());
        record.account_org = usage
            .identity
            .as_ref()
            .and_then(|id| id.account_organization.clone());
        UsageHistorySample {
            record,
            usage: StoredUsageSnapshot {
                usage,
                complete: true,
            },
        }
    }

    #[test]
    fn secondary_history_stops_at_missing_or_changed_allowances() {
        let now = Utc::now();
        let lookback = Duration::hours(6);
        let current = UsageSnapshot {
            secondary: Some(RateWindow::new(80.0)),
            updated_at: now,
            ..UsageSnapshot::empty()
        };
        let mut earlier = current.clone();
        earlier.updated_at -= Duration::hours(2);
        earlier.secondary = Some(RateWindow::new(40.0));
        let earlier = additional_sample(earlier, 1);
        let estimate = |history: &[UsageHistorySample]| {
            forecast_account_secondary("claude", &current, history, lookback, now).unwrap()
        };
        assert_eq!(
            estimate(std::slice::from_ref(&earlier)).velocity_percent_per_hour,
            Some(20.0)
        );
        for secondary in [
            None,
            Some(RateWindow {
                resets_at: Some(now),
                ..RateWindow::new(60.0)
            }),
        ] {
            let barrier = additional_sample(
                UsageSnapshot {
                    secondary,
                    updated_at: now - Duration::hours(1),
                    ..current.clone()
                },
                2,
            );
            assert_eq!(
                estimate(&[earlier.clone(), barrier]).status,
                ForecastStatus::InsufficientData
            );
        }
        assert_eq!(
            forecast_account_secondary("gemini", &current, &[], lookback, now),
            Some(insufficient_forecast())
        );
    }

    #[test]
    fn vertex_gauges_never_receive_cumulative_consumption_forecasts() {
        use crate::test_utils::make_test_provider_payload_minimal;

        let now = Utc::now();
        for kind in ["vertexai_allocation", "vertexai_rate_v2"] {
            let mut previous = additional_usage(now - Duration::hours(1), 10.0, 0.0);
            let mut current = additional_usage(now, 30.0, 0.0);
            for usage in [&mut previous, &mut current] {
                usage.provider_cost = None;
                usage.scoped[0].kind = Some(kind.to_string());
                usage.scoped[0].window.window_minutes = Some(180);
                usage.scoped[0].window.resets_at = Some(now + Duration::hours(1));
            }
            let history = [additional_sample(previous.clone(), 1)];
            let result = forecast_additional_quotas(&current, &history, Duration::hours(6), now);
            assert!(result.scoped_forecasts.is_empty(), "{kind}");
            assert!(result.provider_cost_forecast.is_none());

            let mut payload = make_test_provider_payload_minimal("vertexai", "oauth");
            payload.usage = current.clone();
            assert!(forecast_payload(&payload, None, &history, now).is_none());
            assert!(forecast_from_store(&payload, None, None, now).is_none());

            // The same increasing history still forecasts cumulative quotas.
            previous.scoped[0].kind = Some("weekly_scoped".to_string());
            current.scoped[0].kind = Some("weekly_scoped".to_string());
            let result = forecast_additional_quotas(
                &current,
                &[additional_sample(previous, 1)],
                Duration::hours(6),
                now,
            );
            assert_eq!(result.scoped_forecasts.len(), 1);
            assert_eq!(
                result.scoped_forecasts[0].forecast.method,
                Some(ForecastMethod::RecentHistory)
            );
            assert_float_eq!(
                result.scoped_forecasts[0]
                    .forecast
                    .velocity_percent_per_hour
                    .unwrap(),
                20.0,
                0.01
            );
        }
    }

    #[test]
    fn additional_forecasts_cover_inactive_scoped_and_budget_only_usage() {
        let now = Utc::now();
        let previous = additional_usage(now - Duration::hours(1), 10.0, 20.0);
        let current = additional_usage(now, 30.0, 40.0);
        let result = forecast_additional_quotas(
            &current,
            &[additional_sample(previous, 1)],
            Duration::hours(6),
            now,
        );
        assert!(current.primary.is_none());
        let scoped = &result.scoped_forecasts[0];
        assert_eq!(scoped.scope.label, "Opus");
        assert!(!scoped.scope.is_active);
        assert_eq!(scoped.sample_count, 2);
        assert_eq!(scoped.forecast.status, ForecastStatus::Exhausting);
        assert_eq!(scoped.forecast.method, Some(ForecastMethod::RecentHistory));
        assert_float_eq!(
            scoped.forecast.velocity_percent_per_hour.unwrap(),
            20.0,
            0.01
        );
        assert_float_eq!(
            scoped.forecast.time_to_limit_seconds.unwrap(),
            12_600.0,
            0.01
        );
        assert!(scoped.forecast.will_last_to_reset.is_none());
        let budget = result.provider_cost_forecast.unwrap();
        assert_eq!(budget.sample_count, 2);
        assert_eq!(budget.forecast.status, ForecastStatus::Exhausting);
        assert_float_eq!(budget.velocity_units_per_hour.unwrap(), 20.0, 0.01);
        assert_float_eq!(
            budget.forecast.time_to_limit_seconds.unwrap(),
            28_800.0,
            0.01
        );
    }

    #[test]
    fn additional_forecasts_do_not_invent_period_lengths() {
        let now = Utc::now();
        let mut current = additional_usage(now, 30.0, 40.0);
        current.scoped[0].window.resets_at = Some(now + Duration::hours(1));
        current.provider_cost.as_mut().unwrap().resets_at = Some(now + Duration::days(10));
        let result = forecast_additional_quotas(&current, &[], Duration::hours(6), now);
        for forecast in [
            result.scoped_forecasts[0].forecast,
            result.provider_cost_forecast.unwrap().forecast,
        ] {
            assert_eq!(forecast.status, ForecastStatus::InsufficientData);
            assert!(forecast.method.is_none());
            assert!(forecast.time_to_limit_seconds.is_none());
        }
        current.scoped[0].window.window_minutes = Some(600);
        let result = forecast_additional_quotas(&current, &[], Duration::hours(6), now);
        assert_eq!(
            result.scoped_forecasts[0].forecast.method,
            Some(ForecastMethod::WindowPace),
        );
    }

    #[test]
    fn scoped_forecasts_require_an_exact_unambiguous_model_and_kind() {
        let now = Utc::now();
        let mut previous = additional_usage(now - Duration::hours(1), 10.0, 20.0);
        previous.scoped[0].label = "Sonnet".to_string();
        let mut current = additional_usage(now, 30.0, 40.0);
        let result = forecast_additional_quotas(
            &current,
            &[additional_sample(previous, 1)],
            Duration::hours(6),
            now,
        );
        assert_eq!(result.scoped_forecasts[0].sample_count, 1);
        assert_eq!(
            result.scoped_forecasts[0].reason,
            Some(AdditionalForecastReason::InsufficientHistory),
        );
        current.scoped.push(current.scoped[0].clone());
        let result = forecast_additional_quotas(&current, &[], Duration::hours(6), now);
        assert_eq!(result.scoped_forecasts.len(), 2);
        for scoped in result.scoped_forecasts {
            assert_eq!(scoped.sample_count, 0);
            assert_eq!(
                scoped.reason,
                Some(AdditionalForecastReason::AmbiguousScope)
            );
            assert!(scoped.forecast.velocity_percent_per_hour.is_none());
        }
    }

    #[test]
    fn scoped_discontinuities_and_legacy_rows_do_not_reconnect_older_samples() {
        let now = Utc::now();
        let first = additional_sample(additional_usage(now - Duration::hours(2), 10.0, 20.0), 1);
        let current = additional_usage(now, 30.0, 40.0);
        let middle = additional_sample(additional_usage(now - Duration::hours(1), 20.0, 30.0), 2);
        let mut discontinuities = vec![middle; 6];
        discontinuities[0].usage.usage.scoped.clear();
        discontinuities[1].usage.usage.scoped[0].kind = Some("daily_scoped".to_string());
        discontinuities[2].usage.usage.scoped[0]
            .window
            .window_minutes = Some(300);
        discontinuities[3].usage.usage.scoped[0].window.resets_at = Some(now + Duration::days(1));
        let duplicate = discontinuities[4].usage.usage.scoped[0].clone();
        discontinuities[4].usage.usage.scoped.push(duplicate);
        discontinuities[5].usage.complete = false;
        for middle in discontinuities {
            let result = forecast_additional_quotas(
                &current,
                &[first.clone(), middle],
                Duration::hours(6),
                now,
            );
            assert_eq!(result.scoped_forecasts[0].sample_count, 1);
            assert_eq!(
                result.scoped_forecasts[0].reason,
                Some(AdditionalForecastReason::InsufficientHistory),
            );
        }
    }

    #[test]
    fn budget_discontinuities_do_not_reconnect_a_previous_matching_cap() {
        let now = Utc::now();
        let first = additional_sample(additional_usage(now - Duration::hours(2), 10.0, 20.0), 1);
        let current = additional_usage(now, 30.0, 40.0);
        let middle = additional_sample(additional_usage(now - Duration::hours(1), 20.0, 30.0), 2);
        let mut discontinuities = vec![middle; 6];
        discontinuities[0]
            .usage
            .usage
            .provider_cost
            .as_mut()
            .unwrap()
            .limit = 400.0;
        discontinuities[1]
            .usage
            .usage
            .provider_cost
            .as_mut()
            .unwrap()
            .currency_code = "EUR".to_string();
        discontinuities[2]
            .usage
            .usage
            .provider_cost
            .as_mut()
            .unwrap()
            .period = Some("New period".to_string());
        discontinuities[3]
            .usage
            .usage
            .provider_cost
            .as_mut()
            .unwrap()
            .resets_at = Some(now + Duration::days(1));
        discontinuities[4].usage.usage.provider_cost = None;
        discontinuities[5].usage.complete = false;
        for middle in discontinuities {
            let result = forecast_additional_quotas(
                &current,
                &[first.clone(), middle],
                Duration::hours(6),
                now,
            )
            .provider_cost_forecast
            .unwrap();
            assert_eq!(result.sample_count, 1);
            assert_eq!(
                result.reason,
                Some(AdditionalForecastReason::InsufficientHistory)
            );
            assert!(result.velocity_units_per_hour.is_none());
        }
    }

    #[test]
    fn repeated_budget_timestamps_neither_create_samples_nor_refresh_the_forecast() {
        let now = Utc::now();
        let observed = now - Duration::hours(3);
        let mut first = additional_usage(now - Duration::hours(2), 10.0, 40.0);
        first.provider_cost.as_mut().unwrap().updated_at = observed;
        let mut second = first.clone();
        second.updated_at = now - Duration::hours(1);
        let mut current = first.clone();
        current.updated_at = now;
        let history = [additional_sample(first, 1), additional_sample(second, 2)];
        let forecast = forecast_additional_quotas(&current, &history, Duration::hours(6), now)
            .provider_cost_forecast
            .unwrap();
        assert_eq!(forecast.forecast_as_of, observed);
        assert_eq!(forecast.sample_count, 1);
        assert_eq!(
            forecast.reason,
            Some(AdditionalForecastReason::InsufficientHistory)
        );
        assert!(forecast.forecast.time_to_limit_seconds.is_none());
        current.updated_at = now + Duration::hours(1);
        let later =
            forecast_additional_quotas(&current, &history, Duration::hours(6), current.updated_at)
                .provider_cost_forecast
                .unwrap();
        assert_eq!(
            serde_json::to_value(forecast).unwrap(),
            serde_json::to_value(later).unwrap()
        );
    }

    #[test]
    fn budget_velocity_uses_cost_observations_and_restarts_after_counter_reset() {
        let now = Utc::now();
        let mut older = additional_usage(now - Duration::hours(2), 10.0, 100.0);
        older.provider_cost.as_mut().unwrap().updated_at = now - Duration::hours(4);
        let mut reset = additional_usage(now - Duration::hours(1), 20.0, 10.0);
        reset.provider_cost.as_mut().unwrap().updated_at = now - Duration::hours(3);
        let mut current = additional_usage(now, 30.0, 20.0);
        current.provider_cost.as_mut().unwrap().updated_at = now - Duration::hours(2);
        let result = forecast_additional_quotas(
            &current,
            &[additional_sample(older, 1), additional_sample(reset, 2)],
            Duration::hours(6),
            now + Duration::hours(4),
        )
        .provider_cost_forecast
        .unwrap();
        assert_eq!(result.forecast_as_of, now - Duration::hours(2));
        assert_eq!(result.sample_count, 2);
        assert_float_eq!(result.velocity_units_per_hour.unwrap(), 10.0, 0.01);
        assert_float_eq!(
            result.forecast.time_to_limit_seconds.unwrap(),
            64_800.0,
            0.01
        );
    }

    #[test]
    fn additional_forecasts_reject_changed_identity_and_future_observations() {
        let now = Utc::now();
        let mut previous = additional_usage(now - Duration::hours(1), 10.0, 20.0);
        previous.identity = Some(crate::core::models::ProviderIdentity {
            account_email: Some("old@example.com".to_string()),
            ..Default::default()
        });
        let mut current = additional_usage(now, 30.0, 40.0);
        current.identity = Some(crate::core::models::ProviderIdentity {
            account_email: Some("new@example.com".to_string()),
            ..Default::default()
        });
        let history = [additional_sample(previous, 1)];
        let result = forecast_additional_quotas(&current, &history, Duration::hours(6), now);
        assert_eq!(result.scoped_forecasts[0].sample_count, 1);
        assert_eq!(result.provider_cost_forecast.unwrap().sample_count, 1);
        current.updated_at = now + Duration::minutes(1);
        let result = forecast_additional_quotas(&current, &history, Duration::hours(6), now);
        assert_eq!(
            result.scoped_forecasts[0].reason,
            Some(AdditionalForecastReason::FutureObservation),
        );
        assert_eq!(
            result.provider_cost_forecast.unwrap().reason,
            Some(AdditionalForecastReason::FutureObservation),
        );
    }

    #[test]
    fn uncapped_invalid_and_spent_budgets_report_explicit_states() {
        let now = Utc::now();
        let mut current = additional_usage(now, 30.0, 40.0);
        current.provider_cost.as_mut().unwrap().limit = 0.0;
        let uncapped = forecast_additional_quotas(&current, &[], Duration::hours(6), now)
            .provider_cost_forecast
            .unwrap();
        assert_eq!(uncapped.reason, Some(AdditionalForecastReason::Uncapped));
        assert!(uncapped.forecast.time_to_limit_seconds.is_none());
        current.provider_cost.as_mut().unwrap().limit = -1.0;
        let invalid = forecast_additional_quotas(&current, &[], Duration::hours(6), now)
            .provider_cost_forecast
            .unwrap();
        assert_eq!(
            invalid.reason,
            Some(AdditionalForecastReason::InvalidBudget)
        );
        current.provider_cost.as_mut().unwrap().limit = 40.0;
        let spent = forecast_additional_quotas(&current, &[], Duration::hours(6), now)
            .provider_cost_forecast
            .unwrap();
        assert_eq!(spent.forecast.status, ForecastStatus::LimitReached);
        assert_eq!(spent.forecast.method, Some(ForecastMethod::CurrentUsage));
        assert_float_eq!(spent.forecast.time_to_limit_seconds.unwrap(), 0.0);
    }
}
