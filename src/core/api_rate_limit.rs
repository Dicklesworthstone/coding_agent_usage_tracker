//! Bounded HTTP request budgets keyed only by the connection's peer address.
//!
//! Token buckets allow short bursts while limiting sustained polling. Client
//! records are never evicted while they could still owe request capacity: that
//! would let address churn reset another client's budget. The expiry index holds
//! exactly one record per tracked address, including under repeated denials.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{CautError, Result};

// One request costs one minute of credit; each elapsed nanosecond contributes
// requests_per_minute credits. Integer arithmetic preserves fractional refills.
const REQUEST_CREDIT: u64 = 60_000_000_000;
const MAX_REQUESTS_PER_MINUTE: u32 = 60_000;
const MAX_BURST: u32 = 10_000;
const MAX_CLIENTS: u32 = 65_536;

/// Settings in `[api.rate_limit]`, shared by `serve` and `daemon start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiRateLimitConfig {
    pub enabled: bool,
    /// Sustained requests per minute for each connection IP address.
    pub requests_per_minute: u32,
    /// Maximum requests available immediately after an idle period.
    pub burst: u32,
    /// Bound on distinct active addresses retained in memory.
    pub max_clients: u32,
}

impl Default for ApiRateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            requests_per_minute: 100,
            burst: 20,
            max_clients: 4096,
        }
    }
}

impl ApiRateLimitConfig {
    /// Reject invalid limits even when limiting is temporarily disabled.
    ///
    /// # Errors
    /// Returns an error for zero or excessively large limits.
    pub fn validate(&self) -> Result<()> {
        for (name, value, maximum) in [
            (
                "requests_per_minute",
                self.requests_per_minute,
                MAX_REQUESTS_PER_MINUTE,
            ),
            ("burst", self.burst, MAX_BURST),
            ("max_clients", self.max_clients, MAX_CLIENTS),
        ] {
            if !(1..=maximum).contains(&value) {
                return Err(CautError::Config(format!(
                    "api.rate_limit.{name} must be between 1 and {maximum}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitExceeded {
    pub retry_after_seconds: u64,
}

impl RateLimitExceeded {
    fn after(duration: Duration) -> Self {
        Self {
            retry_after_seconds: duration
                .as_secs()
                .saturating_add(u64::from(duration.subsec_nanos() != 0))
                .max(1),
        }
    }
}

struct Bucket {
    credit: u64,
    updated_at: Instant,
    expires_at: Instant,
}

/// A monitor-wide limiter. Callers synchronize checks across HTTP connections.
pub struct ApiRateLimiter {
    enabled: bool,
    refill_per_nanosecond: u64,
    capacity: u64,
    max_clients: usize,
    idle_timeout: Duration,
    clients: HashMap<IpAddr, Bucket>,
    expires: BTreeSet<(Instant, IpAddr)>,
}

impl ApiRateLimiter {
    pub(crate) fn new(config: &ApiRateLimitConfig) -> Result<Self> {
        config.validate()?;
        let refill_per_nanosecond = u64::from(config.requests_per_minute);
        let capacity = u64::from(config.burst)
            .checked_mul(REQUEST_CREDIT)
            .ok_or_else(|| CautError::Config("HTTP request burst is too large".into()))?;
        let full_refill = Duration::from_nanos(capacity.div_ceil(refill_per_nanosecond));
        Ok(Self {
            enabled: config.enabled,
            refill_per_nanosecond,
            capacity,
            max_clients: usize::try_from(config.max_clients)
                .map_err(|_| CautError::Config("HTTP client limit is too large".into()))?,
            idle_timeout: full_refill.max(Duration::from_secs(60)),
            clients: HashMap::new(),
            expires: BTreeSet::new(),
        })
    }

    /// Admit one request from the transport peer. No HTTP header participates in
    /// identity, and IPv4-mapped IPv6 addresses share the IPv4 address's budget.
    pub(crate) fn check(
        &mut self,
        peer: IpAddr,
        now: Instant,
    ) -> std::result::Result<(), RateLimitExceeded> {
        if !self.enabled {
            return Ok(());
        }
        while let Some(&(deadline, peer)) = self.expires.first() {
            if deadline > now {
                break;
            }
            self.expires.pop_first();
            self.clients.remove(&peer);
        }
        let peer = match peer {
            IpAddr::V6(address) => address.to_ipv4_mapped().map_or(peer, IpAddr::V4),
            IpAddr::V4(_) => peer,
        };
        if !self.clients.contains_key(&peer) && self.clients.len() >= self.max_clients {
            let wait = self.expires.first().map_or(self.idle_timeout, |(at, _)| {
                at.saturating_duration_since(now)
            });
            return Err(RateLimitExceeded::after(wait));
        }
        let expires_at = now
            .checked_add(self.idle_timeout)
            .ok_or_else(|| RateLimitExceeded::after(self.idle_timeout))?;
        let bucket = self.clients.entry(peer).or_insert(Bucket {
            credit: self.capacity,
            updated_at: now,
            expires_at,
        });
        self.expires.remove(&(bucket.expires_at, peer));
        let elapsed = now.saturating_duration_since(bucket.updated_at);
        let elapsed_nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let refill = elapsed_nanos.saturating_mul(self.refill_per_nanosecond);
        bucket.credit = bucket.credit.saturating_add(refill).min(self.capacity);
        // A regressed test clock must not move the refill or expiry baseline back.
        if now >= bucket.updated_at {
            bucket.updated_at = now;
            bucket.expires_at = expires_at;
        }
        self.expires.insert((bucket.expires_at, peer));
        if bucket.credit >= REQUEST_CREDIT {
            bucket.credit -= REQUEST_CREDIT;
            Ok(())
        } else {
            let wait_nanos = (REQUEST_CREDIT - bucket.credit).div_ceil(self.refill_per_nanosecond);
            Err(RateLimitExceeded::after(Duration::from_nanos(wait_nanos)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn peer() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    #[test]
    fn burst_refill_and_retry_delay_preserve_fractional_capacity() {
        let now = Instant::now();
        let mut limits = ApiRateLimiter::new(&ApiRateLimitConfig {
            requests_per_minute: 100,
            burst: 2,
            ..ApiRateLimitConfig::default()
        })
        .unwrap();
        assert!(limits.check(peer(), now).is_ok());
        assert!(limits.check(peer(), now).is_ok());
        assert_eq!(
            limits.check(peer(), now).unwrap_err().retry_after_seconds,
            1
        );
        assert!(
            limits
                .check(peer(), now + Duration::from_millis(300))
                .is_err()
        );
        assert!(
            limits
                .check(peer(), now + Duration::from_millis(599))
                .is_err()
        );
        assert!(
            limits
                .check(peer(), now + Duration::from_millis(600))
                .is_ok()
        );
        assert!(
            limits
                .check(peer(), now + Duration::from_millis(600))
                .is_err()
        );
        assert!(
            limits
                .check(peer(), now + Duration::from_millis(1200))
                .is_ok()
        );
    }

    #[test]
    fn default_budget_allows_normal_polling_but_never_accumulates_unbounded_bursts() {
        let now = Instant::now();
        let config = ApiRateLimitConfig::default();
        let mut limits = ApiRateLimiter::new(&config).unwrap();
        for second in 0..600 {
            assert!(
                limits
                    .check(peer(), now + Duration::from_secs(second))
                    .is_ok()
            );
        }
        let later = now + Duration::from_secs(3600);
        for _ in 0..config.burst {
            assert!(limits.check(peer(), later).is_ok());
        }
        assert!(limits.check(peer(), later).is_err());
    }

    #[test]
    fn mapped_ipv4_shares_a_budget_while_distinct_peers_remain_independent() {
        let now = Instant::now();
        let mut limits = ApiRateLimiter::new(&ApiRateLimitConfig {
            requests_per_minute: 1,
            burst: 1,
            ..ApiRateLimitConfig::default()
        })
        .unwrap();
        assert!(limits.check(peer(), now).is_ok());
        let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        assert_eq!(
            limits.check(mapped, now).unwrap_err().retry_after_seconds,
            60
        );
        assert!(limits.check(IpAddr::V6(Ipv6Addr::LOCALHOST), now).is_ok());
        assert!(limits.check("192.0.2.1".parse().unwrap(), now).is_ok());
    }

    #[test]
    fn address_churn_cannot_evict_active_budgets_or_grow_tracking_memory() {
        let now = Instant::now();
        let mut limits = ApiRateLimiter::new(&ApiRateLimitConfig {
            requests_per_minute: 1,
            burst: 2,
            max_clients: 1,
            ..ApiRateLimitConfig::default()
        })
        .unwrap();
        for _ in 0..2 {
            assert!(limits.check(peer(), now).is_ok());
        }
        for number in 1..=10_000_u128 {
            let other = IpAddr::V6(Ipv6Addr::from(number));
            assert_eq!(
                limits.check(other, now).unwrap_err().retry_after_seconds,
                120
            );
            assert!(limits.check(peer(), now).is_err());
        }
        assert_eq!(limits.clients.len(), 1);
        assert_eq!(limits.expires.len(), 1);
        let next = "192.0.2.1".parse().unwrap();
        // The two-token burst takes two minutes to refill at one request/minute.
        assert!(limits.check(next, now + Duration::from_secs(119)).is_err());
        assert!(limits.check(next, now + Duration::from_secs(120)).is_ok());
        assert_eq!(limits.clients.len(), 1);
        assert_eq!(limits.expires.len(), 1);
        assert!(
            limits
                .check(peer(), now + Duration::from_secs(120))
                .is_err()
        );
    }

    #[test]
    fn backward_time_does_not_create_refills() {
        let now = Instant::now();
        let mut limits = ApiRateLimiter::new(&ApiRateLimitConfig {
            requests_per_minute: 60,
            burst: 1,
            ..ApiRateLimitConfig::default()
        })
        .unwrap();
        let later = now + Duration::from_secs(2);
        assert!(limits.check(peer(), later).is_ok());
        assert!(limits.check(peer(), now).is_err());
        assert!(limits.check(peer(), later).is_err());
        assert!(limits.check(peer(), later + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn disabled_limiter_retains_no_client_state() {
        let mut limits = ApiRateLimiter::new(&ApiRateLimitConfig {
            enabled: false,
            ..ApiRateLimitConfig::default()
        })
        .unwrap();
        for number in 1..=1000_u128 {
            assert!(
                limits
                    .check(IpAddr::V6(Ipv6Addr::from(number)), Instant::now())
                    .is_ok()
            );
        }
        assert!(limits.clients.is_empty());
        assert!(limits.expires.is_empty());
    }

    #[test]
    fn configuration_bounds_apply_before_arithmetic_and_when_disabled() {
        for enabled in [true, false] {
            for invalid in [0, u32::MAX] {
                for config in [
                    ApiRateLimitConfig {
                        enabled,
                        requests_per_minute: invalid,
                        ..ApiRateLimitConfig::default()
                    },
                    ApiRateLimitConfig {
                        enabled,
                        burst: invalid,
                        ..ApiRateLimitConfig::default()
                    },
                    ApiRateLimitConfig {
                        enabled,
                        max_clients: invalid,
                        ..ApiRateLimitConfig::default()
                    },
                ] {
                    assert!(ApiRateLimiter::new(&config).is_err());
                }
            }
        }
        let max = ApiRateLimitConfig {
            requests_per_minute: MAX_REQUESTS_PER_MINUTE,
            burst: MAX_BURST,
            max_clients: MAX_CLIENTS,
            ..ApiRateLimitConfig::default()
        };
        assert!(ApiRateLimiter::new(&max).is_ok());
    }
}
