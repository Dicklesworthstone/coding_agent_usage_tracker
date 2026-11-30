//! Per-provider circuit breakers for long-running usage polling.
//!
//! The caller serializes polling, and a half-open circuit admits one probe.
//! Monotonic elapsed time enforces cooldowns; wall-clock times are only for
//! health output. Provider `Retry-After` delays take precedence over backoff.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::error::{CautError, ErrorCategory};
use crate::storage::CircuitState;

/// Polling policy. Repeated failed probes back off up to the maximum delay.
#[derive(Debug, Clone, Copy)]
pub struct CircuitConfig {
    pub failure_threshold: u32,
    pub open_duration: Duration,
    pub maximum_open_duration: Duration,
}

impl Default for CircuitConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            open_duration: Duration::from_secs(60),
            maximum_open_duration: Duration::from_secs(15 * 60),
        }
    }
}

/// Non-secret state exposed by the daemon health endpoint.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitHealth {
    pub provider: String,
    pub state: CircuitState,
    pub consecutive_failures: u32,
    pub last_success: Option<DateTime<Utc>>,
    pub last_failure: Option<DateTime<Utc>>,
    pub opened_at: Option<DateTime<Utc>>,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub retry_after_seconds: Option<u64>,
    pub last_error_code: Option<&'static str>,
    pub last_failure_kind: Option<FailureKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FailureKind {
    RateLimited,
    Authentication,
    Provider,
}

impl FailureKind {
    fn of(error: &CautError) -> Self {
        if matches!(
            error,
            CautError::RateLimited { .. }
                | CautError::ProviderApiError {
                    status_code: Some(429),
                    ..
                }
        ) {
            Self::RateLimited
        } else if error.category() == ErrorCategory::Authentication {
            Self::Authentication
        } else {
            Self::Provider
        }
    }
}

/// One provider's polling state. It never stores credentials or error bodies.
#[derive(Debug)]
pub struct CircuitBreaker {
    config: CircuitConfig,
    state: CircuitState,
    consecutive_failures: u32,
    openings: u32,
    retry_started: Option<Instant>,
    retry_delay: Duration,
    opened_at: Option<DateTime<Utc>>,
    last_success: Option<DateTime<Utc>>,
    last_failure: Option<DateTime<Utc>>,
    last_error_code: Option<&'static str>,
    last_failure_kind: Option<FailureKind>,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(CircuitConfig::default())
    }
}

impl CircuitBreaker {
    pub(crate) fn new(mut config: CircuitConfig) -> Self {
        config.failure_threshold = config.failure_threshold.max(1);
        config.open_duration = config.open_duration.max(Duration::from_secs(1));
        config.maximum_open_duration = config.maximum_open_duration.max(config.open_duration);
        Self {
            config,
            state: CircuitState::Closed,
            consecutive_failures: 0,
            openings: 0,
            retry_started: None,
            retry_delay: Duration::ZERO,
            opened_at: None,
            last_success: None,
            last_failure: None,
            last_error_code: None,
            last_failure_kind: None,
        }
    }

    /// Reserve the only probe when an open circuit's cooldown has elapsed.
    pub(crate) fn try_acquire(&mut self, now: Instant) -> bool {
        match self.state {
            CircuitState::Closed => true,
            CircuitState::Open if self.remaining_delay(now).is_zero() => {
                self.state = CircuitState::HalfOpen;
                true
            }
            CircuitState::Open | CircuitState::HalfOpen => false,
        }
    }

    pub(crate) const fn record_success(&mut self, now: DateTime<Utc>) {
        self.reset();
        self.last_success = Some(now);
    }

    pub(crate) fn record_failure(
        &mut self,
        error: &CautError,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_failure = Some(wall_now);
        self.last_error_code = Some(error.error_code());
        let kind = FailureKind::of(error);
        self.last_failure_kind = Some(kind);
        if self.state == CircuitState::HalfOpen
            || self.consecutive_failures >= self.config.failure_threshold
            || matches!(kind, FailureKind::RateLimited | FailureKind::Authentication)
        {
            let multiplier = 1_u32 << self.openings.min(30);
            let backoff = self
                .config
                .open_duration
                .saturating_mul(multiplier)
                .min(self.config.maximum_open_duration);
            // An API's explicit retry delay must never be shortened by our cap.
            self.retry_delay = error
                .retry_after()
                .map_or(backoff, |delay| delay.max(backoff));
            self.openings = self.openings.saturating_add(1);
            self.retry_started = Some(now);
            self.opened_at = Some(wall_now);
            self.state = CircuitState::Open;
        }
    }

    /// A configuration/storage failure before a fetch must not strand a probe.
    pub(crate) fn cancel_probe(&mut self) {
        if self.state == CircuitState::HalfOpen {
            self.state = CircuitState::Open;
        }
    }

    /// New credentials can recover an auth failure immediately. They do not
    /// bypass a provider's active rate-limit cooldown.
    pub(crate) fn credentials_changed(&mut self, now: Instant) {
        if self.last_failure_kind == Some(FailureKind::RateLimited)
            && !self.remaining_delay(now).is_zero()
        {
            return;
        }
        self.reset();
    }

    pub(crate) fn health(
        &self,
        provider: &str,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) -> CircuitHealth {
        let remaining = (self.state == CircuitState::Open).then(|| self.remaining_delay(now));
        CircuitHealth {
            provider: provider.to_string(),
            state: self.state,
            consecutive_failures: self.consecutive_failures,
            last_success: self.last_success,
            last_failure: self.last_failure,
            opened_at: self.opened_at,
            next_retry_at: remaining.and_then(|delay| {
                chrono::Duration::from_std(delay)
                    .ok()
                    .and_then(|delay| wall_now.checked_add_signed(delay))
            }),
            retry_after_seconds: remaining.map(|delay| {
                delay
                    .as_secs()
                    .saturating_add(u64::from(delay.subsec_nanos() > 0))
            }),
            last_error_code: self.last_error_code,
            last_failure_kind: self.last_failure_kind,
        }
    }

    fn remaining_delay(&self, now: Instant) -> Duration {
        self.retry_started.map_or(Duration::ZERO, |started| {
            self.retry_delay
                .saturating_sub(now.saturating_duration_since(started))
        })
    }

    const fn reset(&mut self) {
        self.state = CircuitState::Closed;
        self.consecutive_failures = 0;
        self.openings = 0;
        self.retry_started = None;
        self.retry_delay = Duration::ZERO;
        self.opened_at = None;
        self.last_error_code = None;
        self.last_failure_kind = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable() -> CautError {
        CautError::ProviderUnavailable {
            provider: "codex".into(),
            message: "unavailable".into(),
        }
    }

    #[test]
    fn opens_after_threshold_and_allows_only_one_recovery_probe() {
        let mut circuit = CircuitBreaker::default();
        let now = Instant::now();
        let wall = Utc::now();
        for failures in 1..=3 {
            assert!(circuit.try_acquire(now));
            circuit.record_failure(&unavailable(), now, wall);
            assert_eq!(
                circuit.health("codex", now, wall).consecutive_failures,
                failures
            );
        }
        assert!(!circuit.try_acquire(now + Duration::from_secs(59)));
        assert!(circuit.try_acquire(now + Duration::from_secs(60)));
        assert!(!circuit.try_acquire(now + Duration::from_secs(60)));
        assert_eq!(
            circuit.health("codex", now, wall).state,
            CircuitState::HalfOpen
        );
        circuit.record_success(wall);
        assert!(circuit.try_acquire(now));
        let health = circuit.health("codex", now, wall);
        assert_eq!(health.state, CircuitState::Closed);
        assert_eq!(health.consecutive_failures, 0);
        assert!(health.retry_after_seconds.is_none());
        assert!(health.last_error_code.is_none());
        assert_eq!(health.last_success, Some(wall));
    }

    #[test]
    fn rate_limits_open_immediately_and_honor_retry_after_beyond_backoff_cap() {
        let mut circuit = CircuitBreaker::default();
        let now = Instant::now();
        let wall = Utc::now();
        circuit.record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(3600)),
                message: "throttled".into(),
            },
            now,
            wall,
        );
        let health = circuit.health("codex", now, wall);
        assert_eq!(health.state, CircuitState::Open);
        assert_eq!(health.retry_after_seconds, Some(3600));
        assert_eq!(
            health.next_retry_at,
            Some(wall + chrono::Duration::hours(1))
        );
        assert!(!circuit.try_acquire(now + Duration::from_secs(3599)));
        assert!(circuit.try_acquire(now + Duration::from_secs(3600)));
    }

    #[test]
    fn generic_http_429_also_opens_immediately_without_a_retry_header() {
        let mut circuit = CircuitBreaker::default();
        let now = Instant::now();
        let wall = Utc::now();
        circuit.record_failure(
            &CautError::ProviderApiError {
                provider: "codex".into(),
                status_code: Some(429),
                message: "throttled".into(),
            },
            now,
            wall,
        );
        let health = circuit.health("codex", now, wall);
        assert_eq!(health.last_failure_kind, Some(FailureKind::RateLimited));
        assert_eq!(health.retry_after_seconds, Some(60));
        assert!(!circuit.try_acquire(now));
    }

    #[test]
    fn failed_probes_back_off_and_success_resets_the_backoff() {
        let mut circuit = CircuitBreaker::new(CircuitConfig {
            failure_threshold: 1,
            open_duration: Duration::from_secs(10),
            maximum_open_duration: Duration::from_secs(40),
        });
        let mut now = Instant::now();
        let wall = Utc::now();
        for delay in [10, 20, 40, 40] {
            assert!(circuit.try_acquire(now));
            circuit.record_failure(&unavailable(), now, wall);
            assert_eq!(
                circuit.health("codex", now, wall).retry_after_seconds,
                Some(delay)
            );
            assert!(!circuit.try_acquire(now));
            now += Duration::from_secs(delay);
        }
        assert!(circuit.try_acquire(now));
        circuit.record_success(wall);
        circuit.record_failure(&unavailable(), now, wall);
        assert_eq!(
            circuit.health("codex", now, wall).retry_after_seconds,
            Some(10)
        );
    }

    #[test]
    fn credential_changes_recover_auth_but_preserve_active_throttling() {
        let mut circuit = CircuitBreaker::default();
        let now = Instant::now();
        let wall = Utc::now();
        circuit.record_failure(
            &CautError::AuthExpired {
                provider: "codex".into(),
            },
            now,
            wall,
        );
        assert!(!circuit.try_acquire(now));
        circuit.credentials_changed(now);
        assert!(circuit.try_acquire(now));
        circuit.record_failure(
            &CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(90)),
                message: "throttled".into(),
            },
            now,
            wall,
        );
        circuit.credentials_changed(now + Duration::from_secs(10));
        assert!(!circuit.try_acquire(now + Duration::from_secs(10)));
        circuit.credentials_changed(now + Duration::from_secs(90));
        assert!(circuit.try_acquire(now + Duration::from_secs(90)));
    }

    #[test]
    fn canceled_probe_can_retry_without_another_failure() {
        let mut circuit = CircuitBreaker::new(CircuitConfig {
            failure_threshold: 1,
            ..CircuitConfig::default()
        });
        let now = Instant::now();
        let wall = Utc::now();
        circuit.record_failure(&unavailable(), now, wall);
        let ready = now + Duration::from_secs(60);
        assert!(circuit.try_acquire(ready));
        circuit.cancel_probe();
        assert!(circuit.try_acquire(ready));
        assert_eq!(circuit.health("codex", ready, wall).consecutive_failures, 1);
    }

    #[test]
    fn health_rounds_remaining_delay_up_and_clock_reversal_does_not_skip_cooldown() {
        let mut circuit = CircuitBreaker::new(CircuitConfig {
            failure_threshold: 1,
            ..CircuitConfig::default()
        });
        let now = Instant::now();
        let wall = Utc::now();
        circuit.record_failure(&unavailable(), now, wall);
        let later = now + Duration::from_millis(500);
        assert_eq!(
            circuit.health("codex", later, wall).retry_after_seconds,
            Some(60)
        );
        assert!(
            !circuit.try_acquire(
                now.checked_sub(Duration::from_secs(1))
                    .expect("monotonic test clock supports a one-second reversal")
            )
        );
    }
}
