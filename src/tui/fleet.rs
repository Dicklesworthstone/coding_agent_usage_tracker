//! Read-only fleet observations supplied by the daemon's account history.
//!
//! A successful HTTP read establishes connectivity, not current account quota.
//! Freshness, completeness and reset checks always use the stored observation.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::cli::args::{DashboardArgs, QueryArgs};
use crate::core::models::{
    CreditsSnapshot, ProviderIdentity, ProviderPayload, UsageCacheInfo, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

use super::history::AccountHistory;

#[derive(Debug, Clone)]
pub(super) struct DaemonSource {
    query: QueryArgs,
    providers: Option<Vec<Provider>>,
}

impl DaemonSource {
    pub(super) fn from_args(args: &DashboardArgs) -> Result<Self> {
        if args.interval == 0 {
            return Err(CautError::Config(
                "Dashboard refresh interval must be greater than zero".into(),
            ));
        }
        let providers = match args.provider.as_deref().map(str::trim) {
            None => None,
            Some(value) if value.eq_ignore_ascii_case("all") => None,
            Some(value) if value.eq_ignore_ascii_case("both") => {
                Some(vec![Provider::Codex, Provider::Claude])
            }
            Some(value) => Some(vec![Provider::from_cli_name(value)?]),
        };
        Ok(Self {
            query: QueryArgs {
                endpoint: "accounts".into(),
                host: None,
                port: None,
                pid_file: args.pid_file.clone(),
                api_token_file: args.api_token_file.clone(),
                timeout: 5,
            },
            providers,
        })
    }

    pub(super) async fn fetch(&self) -> Result<FleetSnapshot> {
        let body = crate::cli::query::fetch_response(&self.query).await?;
        let mut snapshot = parse_snapshot(&body, Utc::now())?;
        if let Some(providers) = &self.providers {
            snapshot
                .accounts
                .retain(|account| providers.contains(&account.key.provider));
        }
        Ok(snapshot)
    }

    /// Reuse the daemon's authenticated, read-only history endpoint. Encoding
    /// the registry ID as a query value keeps labels and URL syntax separate.
    pub(super) async fn fetch_history(&self, account: &AccountKey) -> Result<AccountHistory> {
        let mut endpoint = reqwest::Url::parse("http://localhost/")
            .map_err(|error| CautError::Config(format!("Invalid history URL: {error}")))?;
        endpoint.set_path(&format!("/api/v1/history/{}", account.provider.cli_name()));
        endpoint
            .query_pairs_mut()
            .append_pair("account", &account.id)
            .append_pair("resolution", "daily")
            .append_pair("days", "7")
            .append_pair("limit", "7");
        let mut query = self.query.clone();
        // Only borrow URL's encoding; connection discovery remains in query.
        query.endpoint = format!(
            "{}?{}",
            endpoint.path(),
            endpoint.query().unwrap_or_default()
        );
        let body = crate::cli::query::fetch_response(&query).await?;
        AccountHistory::parse(&body, account)
    }
}

/// Stable registry identity, independent of mutable labels or login email.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct AccountKey {
    pub(super) provider: Provider,
    pub(super) id: String,
}

#[derive(Debug, Clone)]
struct ObservedAccount {
    key: AccountKey,
    payload: ProviderPayload,
    complete: bool,
    fetched_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub(super) struct FleetSnapshot {
    accounts: Vec<ObservedAccount>,
    errors: Vec<String>,
    last_refresh: Option<DateTime<Utc>>,
}

/// Whitelist the public observation fields; credential metadata is never needed.
#[derive(Deserialize)]
struct AccountsResponse {
    #[serde(rename = "schemaVersion")]
    schema_version: String,
    accounts: Vec<StoredAccount>,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(rename = "lastRefresh")]
    last_refresh: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct StoredAccount {
    account_id: String,
    provider: String,
    label: Option<String>,
    account_email: Option<String>,
    account_org: Option<String>,
    fetched_at: DateTime<Utc>,
    source: String,
    usage: UsageSnapshot,
    #[serde(default)]
    usage_complete: bool,
    credits_remaining: Option<f64>,
}

pub(super) fn parse_snapshot(body: &str, now: DateTime<Utc>) -> Result<FleetSnapshot> {
    let response: AccountsResponse = serde_json::from_str(body)
        .map_err(|_| CautError::Config("Daemon returned an invalid accounts response".into()))?;
    if response.schema_version != "caut.v1" {
        return Err(CautError::Config(
            "Daemon accounts response uses an unsupported schema version".into(),
        ));
    }
    let mut keys = HashSet::new();
    let mut accounts = Vec::with_capacity(response.accounts.len());
    for mut stored in response.accounts {
        let provider = Provider::from_cli_name(&stored.provider)
            .map_err(|_| CautError::Config("Daemon returned an unknown account provider".into()))?;
        let key = AccountKey {
            provider,
            id: stored.account_id,
        };
        if key.id.trim().is_empty() || !keys.insert(key.clone()) {
            return Err(CautError::Config(
                "Daemon returned missing or duplicate account identities".into(),
            ));
        }
        if stored.usage.identity.is_none()
            && (stored.account_email.is_some() || stored.account_org.is_some())
        {
            stored.usage.identity = Some(ProviderIdentity {
                account_email: stored.account_email.clone(),
                account_organization: stored.account_org,
                login_method: None,
            });
        }
        let label = stored
            .label
            .filter(|value| !value.trim().is_empty())
            .or(stored.account_email)
            .or_else(|| {
                stored
                    .usage
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.account_email.clone())
            })
            .unwrap_or_else(|| format!("Account {}", key.id));
        let observed_at = stored.fetched_at.min(stored.usage.updated_at);
        let cache = UsageCacheInfo {
            cached_at: observed_at,
            age_seconds: age_seconds(observed_at, now),
            stale: stored.fetched_at > now
                || stored.usage.updated_at > now
                || age_seconds(observed_at, now) > DEFAULT_OFFLINE_TTL_SECS,
            reason: "history".into(),
            fetch_error: None,
        };
        let credits = stored
            .credits_remaining
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|remaining| CreditsSnapshot {
                remaining,
                events: Vec::new(),
                updated_at: observed_at,
            });
        accounts.push(ObservedAccount {
            key,
            complete: stored.usage_complete,
            fetched_at: stored.fetched_at,
            payload: ProviderPayload {
                provider: provider.cli_name().into(),
                account: Some(display_text(&label)),
                version: None,
                source: display_text(&stored.source),
                observation_scope: None,
                selected_account_id: None,
                cache: Some(cache),
                forecasts: None,
                status: None,
                usage: stored.usage,
                credits,
                antigravity_plan_info: None,
                openai_dashboard: None,
                auth_warning: None,
            },
        });
    }
    Ok(FleetSnapshot {
        accounts,
        errors: response
            .errors
            .iter()
            .map(|error| display_text(error))
            .collect(),
        last_refresh: response.last_refresh,
    })
}

pub(super) fn display_text(value: &str) -> String {
    let mut clean = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            clean.extend(character.escape_default());
        } else {
            clean.push(character);
        }
    }
    clean
}

pub(super) fn age_seconds(observed_at: DateTime<Utc>, now: DateTime<Utc>) -> u64 {
    u64::try_from((now - observed_at).num_seconds()).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuotaState {
    Available,
    NearLimit,
    LimitReached,
    Blocked,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct QuotaAssessment {
    pub(super) state: QuotaState,
    pub(super) headroom: Option<f64>,
    pub(super) detail: &'static str,
}

impl QuotaAssessment {
    const fn unknown(detail: &'static str) -> Self {
        Self {
            state: QuotaState::Unknown,
            headroom: None,
            detail,
        }
    }
}

impl ObservedAccount {
    fn observed_at(&self) -> DateTime<Utc> {
        self.fetched_at.min(self.payload.usage.updated_at)
    }

    fn assessment(&self, now: DateTime<Utc>) -> QuotaAssessment {
        let usage = &self.payload.usage;
        if self.fetched_at > now || usage.updated_at > now {
            return QuotaAssessment::unknown(
                "Future observation timestamp; check the daemon clock",
            );
        }
        if age_seconds(self.observed_at(), now) > DEFAULT_OFFLINE_TTL_SECS {
            return QuotaAssessment {
                state: QuotaState::Stale,
                headroom: None,
                detail: "Observation is over an hour old; current quota is unknown",
            };
        }

        if usage.ordinary_usage_allowed == Some(false) {
            return QuotaAssessment {
                state: QuotaState::Blocked,
                headroom: None,
                detail: "Ordinary requests unavailable at this observation",
            };
        }

        let mut uncertain = !self.complete;
        let mut worst: Option<f64> = None;
        for window in [
            usage.primary.as_ref(),
            usage.secondary.as_ref(),
            usage.tertiary.as_ref(),
        ]
        .into_iter()
        .flatten()
        .chain(usage.scoped.iter().map(|scoped| &scoped.window))
        {
            if !window.used_percent.is_finite()
                || window.used_percent < 0.0
                || window.resets_at.is_some_and(|reset| reset <= now)
            {
                uncertain = true;
            } else {
                worst = Some(worst.unwrap_or(0.0).max(window.used_percent));
            }
        }
        if let Some(cost) = &usage.provider_cost {
            if !cost.used.is_finite()
                || cost.used < 0.0
                || !cost.limit.is_finite()
                || cost.limit < 0.0
            {
                uncertain = true;
            } else if cost.limit > 0.0 {
                if cost.updated_at > now
                    || age_seconds(cost.updated_at, now) > DEFAULT_OFFLINE_TTL_SECS
                    || cost.resets_at.is_some_and(|reset| reset <= now)
                {
                    uncertain = true;
                } else if let Some(percent) = cost.used_percent() {
                    worst = Some(worst.unwrap_or(0.0).max(percent));
                }
            }
        }
        if worst.is_some_and(|percent| percent >= 100.0) {
            return QuotaAssessment {
                state: QuotaState::LimitReached,
                headroom: Some(0.0),
                detail: "At least one reported quota has reached its limit",
            };
        }
        if uncertain {
            return QuotaAssessment::unknown(
                "Partial, reset or invalid quota data; refresh before relying on capacity",
            );
        }
        worst.map_or_else(
            || QuotaAssessment::unknown("No capped quota was reported"),
            |percent| QuotaAssessment {
                state: if percent >= 75.0 {
                    QuotaState::NearLimit
                } else {
                    QuotaState::Available
                },
                headroom: Some((100.0 - percent).max(0.0)),
                detail: if percent >= 75.0 {
                    "At least one reported quota is 75% or more used"
                } else {
                    "Reported quotas are below 75% used"
                },
            },
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum FleetOrder {
    #[default]
    Headroom,
    Name,
    Recent,
}

impl FleetOrder {
    const fn label(self) -> &'static str {
        match self {
            Self::Headroom => "headroom",
            Self::Name => "name",
            Self::Recent => "recent observation",
        }
    }
}

#[derive(Debug)]
enum ConnectionState {
    Connecting,
    Connected,
    Unavailable(String),
}

pub(super) struct FleetState {
    pub(super) source: DaemonSource,
    snapshot: FleetSnapshot,
    connection: ConnectionState,
    last_read: Option<DateTime<Utc>>,
    provider_filter: Option<Provider>,
    order: FleetOrder,
    visible: Vec<usize>,
}

impl FleetState {
    pub(super) fn new(source: DaemonSource) -> Self {
        Self {
            source,
            snapshot: FleetSnapshot::default(),
            connection: ConnectionState::Connecting,
            last_read: None,
            provider_filter: None,
            order: FleetOrder::default(),
            visible: Vec::new(),
        }
    }

    pub(super) fn update(&mut self, snapshot: FleetSnapshot, now: DateTime<Utc>) {
        self.snapshot = snapshot;
        self.connection = ConnectionState::Connected;
        self.last_read = Some(now);
        self.reorder(now);
    }

    pub(super) fn fail(&mut self, error: &CautError) {
        self.connection = ConnectionState::Unavailable(display_text(&error.to_string()));
    }

    pub(super) fn key_at(&self, index: usize) -> Option<&AccountKey> {
        self.visible
            .get(index)
            .map(|&row| &self.snapshot.accounts[row].key)
    }

    pub(super) fn position(&self, key: &AccountKey) -> Option<usize> {
        self.visible
            .iter()
            .position(|&row| self.snapshot.accounts[row].key == *key)
    }

    pub(super) fn payloads(&self) -> Vec<ProviderPayload> {
        self.visible
            .iter()
            .map(|&row| self.snapshot.accounts[row].payload.clone())
            .collect()
    }

    pub(super) fn warnings(&self) -> Vec<String> {
        let mut errors = self.snapshot.errors.clone();
        if let ConnectionState::Unavailable(error) = &self.connection {
            errors.insert(0, format!("Daemon unavailable: {error}"));
        }
        errors
    }

    pub(super) fn oldest_observation(&self) -> Option<DateTime<Utc>> {
        self.visible
            .iter()
            .map(|&row| self.snapshot.accounts[row].observed_at())
            .min()
    }

    pub(super) fn cycle_provider(&mut self, backwards: bool, now: DateTime<Utc>) {
        let mut providers: Vec<_> = self
            .snapshot
            .accounts
            .iter()
            .map(|account| account.key.provider)
            .collect();
        providers.sort_by_key(|provider| provider.cli_name());
        providers.dedup();
        let filters: Vec<_> = std::iter::once(None)
            .chain(providers.into_iter().map(Some))
            .collect();
        self.provider_filter = filters
            .iter()
            .position(|provider| *provider == self.provider_filter)
            .and_then(|index| {
                let next = if backwards {
                    (index + filters.len() - 1) % filters.len()
                } else {
                    (index + 1) % filters.len()
                };
                filters[next]
            });
        self.reorder(now);
    }

    pub(super) fn cycle_order(&mut self, now: DateTime<Utc>) {
        self.order = match self.order {
            FleetOrder::Headroom => FleetOrder::Name,
            FleetOrder::Name => FleetOrder::Recent,
            FleetOrder::Recent => FleetOrder::Headroom,
        };
        self.reorder(now);
    }

    pub(super) fn refresh_order(&mut self, now: DateTime<Utc>) -> bool {
        self.reorder(now)
    }

    fn reorder(&mut self, now: DateTime<Utc>) -> bool {
        let previous = std::mem::take(&mut self.visible);
        self.visible = (0..self.snapshot.accounts.len())
            .filter(|&row| {
                self.provider_filter
                    .is_none_or(|provider| self.snapshot.accounts[row].key.provider == provider)
            })
            .collect();
        self.visible.sort_by(|&left, &right| {
            let left = &self.snapshot.accounts[left];
            let right = &self.snapshot.accounts[right];
            left.key
                .provider
                .cli_name()
                .cmp(right.key.provider.cli_name())
                .then_with(|| match self.order {
                    FleetOrder::Headroom => right
                        .assessment(now)
                        .headroom
                        .partial_cmp(&left.assessment(now).headroom)
                        .unwrap_or(std::cmp::Ordering::Equal),
                    FleetOrder::Recent => right.observed_at().cmp(&left.observed_at()),
                    FleetOrder::Name => std::cmp::Ordering::Equal,
                })
                .then_with(|| left.payload.account.cmp(&right.payload.account))
                .then_with(|| left.key.id.cmp(&right.key.id))
        });
        previous != self.visible
    }

    pub(super) fn view(&self, now: DateTime<Utc>) -> FleetView {
        let panels: Vec<_> = self
            .visible
            .iter()
            .map(|&row| {
                let account = &self.snapshot.accounts[row];
                StoredPanel {
                    account_id: display_text(&account.key.id),
                    complete: account.complete,
                    observed_at: account.observed_at(),
                    assessment: account.assessment(now),
                }
            })
            .collect();
        let mut counts = FleetCounts::default();
        for panel in &panels {
            match panel.assessment.state {
                QuotaState::Available => counts.available += 1,
                QuotaState::NearLimit => counts.near_limit += 1,
                QuotaState::LimitReached => counts.limit_reached += 1,
                QuotaState::Blocked => counts.blocked += 1,
                QuotaState::Stale => counts.stale += 1,
                QuotaState::Unknown => counts.unknown += 1,
            }
        }
        let connection = match &self.connection {
            ConnectionState::Connecting => "Connecting to daemon...".to_string(),
            ConnectionState::Connected => self.last_read.map_or_else(
                || "Daemon connected".to_string(),
                |time| {
                    format!(
                        "Daemon connected; last read {}s ago",
                        age_seconds(time, now)
                    )
                },
            ),
            ConnectionState::Unavailable(_) => {
                "Daemon unavailable; retaining last received observations".to_string()
            }
        };
        FleetView {
            connection,
            counts,
            panels,
            total_accounts: self.snapshot.accounts.len(),
            filter: self.provider_filter.map_or("all", Provider::cli_name),
            order: self.order.label(),
            last_refresh: self.snapshot.last_refresh,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct FleetCounts {
    pub(super) available: usize,
    pub(super) near_limit: usize,
    pub(super) limit_reached: usize,
    pub(super) blocked: usize,
    pub(super) stale: usize,
    pub(super) unknown: usize,
}

pub(super) struct StoredPanel {
    pub(super) account_id: String,
    pub(super) complete: bool,
    pub(super) observed_at: DateTime<Utc>,
    pub(super) assessment: QuotaAssessment,
}

pub(super) struct FleetView {
    pub(super) connection: String,
    pub(super) counts: FleetCounts,
    pub(super) panels: Vec<StoredPanel>,
    pub(super) total_accounts: usize,
    pub(super) filter: &'static str,
    pub(super) order: &'static str,
    pub(super) last_refresh: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use clap::Parser;
    use serde_json::{Value, json};

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn row(id: &str, provider: &str, label: &str, percent: f64) -> Value {
        json!({
            "account_id": id,
            "provider": provider,
            "label": label,
            "source": "oauth",
            "fetched_at": now(),
            "usage_complete": true,
            "usage": {
                "updatedAt": now(),
                "primary": {
                    "usedPercent": percent,
                    "resetsAt": now() + Duration::hours(3)
                }
            }
        })
    }

    fn snapshot(rows: Vec<Value>) -> FleetSnapshot {
        parse_snapshot(
            &json!({
                "schemaVersion": "caut.v1",
                "accounts": Value::Array(rows),
                "lastRefresh": now(),
                "errors": []
            })
            .to_string(),
            now(),
        )
        .unwrap()
    }

    fn source() -> DaemonSource {
        DaemonSource::from_args(&DashboardArgs::parse_from(["dashboard", "--daemon"])).unwrap()
    }

    #[test]
    fn parsing_preserves_identity_age_and_partial_coverage() {
        let mut first = row("a", "claude", "shared label", 25.0);
        first["fetched_at"] = json!(now() - Duration::hours(2));
        first["usage"]["updatedAt"] = first["fetched_at"].clone();
        first["usage_complete"] = json!(false);
        let data = snapshot(vec![first, row("b", "claude", "shared label", 50.0)]);
        assert_ne!(data.accounts[0].key, data.accounts[1].key);
        assert_eq!(data.accounts[0].observed_at(), now() - Duration::hours(2));
        assert!(!data.accounts[0].complete);
        assert!(
            data.accounts
                .iter()
                .all(|account| account.payload.forecasts.is_none())
        );
        assert!(
            data.accounts
                .iter()
                .all(|account| account.payload.cache.is_some())
        );
        assert_eq!(data.accounts[0].assessment(now()).state, QuotaState::Stale);

        let duplicate = row("a", "claude", "different label", 0.0);
        let body = json!({"schemaVersion":"caut.v1", "accounts":[duplicate.clone(),duplicate]});
        assert!(parse_snapshot(&body.to_string(), now()).is_err());
        assert!(parse_snapshot(r#"{"schemaVersion":"future","accounts":[]}"#, now()).is_err());
    }

    #[test]
    fn statuses_use_all_reported_constraints_and_partial_rows_cannot_look_available() {
        let mut partial = row("partial", "claude", "partial", 10.0);
        partial["usage_complete"] = json!(false);
        let mut partial_reached = partial.clone();
        partial_reached["account_id"] = json!("partial-reached");
        partial_reached["usage"]["primary"]["usedPercent"] = json!(100.0);
        let mut secondary = row("secondary", "claude", "secondary", 5.0);
        secondary["usage"]["secondary"] = json!({"usedPercent": 85.0});
        let mut tertiary = row("tertiary", "claude", "tertiary", 5.0);
        tertiary["usage"]["tertiary"] = json!({"usedPercent": 100.0});
        let mut scoped = row("scoped", "gemini", "scoped", 5.0);
        scoped["usage"]["scoped"] = json!([{
            "label": "Pro", "window": {"usedPercent": 100.0}
        }]);
        let mut spend = row("spend", "cursor", "spend", 5.0);
        spend["usage"]["providerCost"] = json!({
            "used": 95.0, "limit": 100.0, "currencyCode":"USD", "updatedAt":now()
        });
        let data = snapshot(vec![
            partial,
            partial_reached,
            secondary,
            tertiary,
            scoped,
            spend,
        ]);
        let states: Vec<_> = data
            .accounts
            .iter()
            .map(|account| account.assessment(now()).state)
            .collect();
        assert_eq!(
            states,
            [
                QuotaState::Unknown,
                QuotaState::LimitReached,
                QuotaState::NearLimit,
                QuotaState::LimitReached,
                QuotaState::LimitReached,
                QuotaState::NearLimit,
            ]
        );
    }

    #[test]
    fn ordinary_access_denial_is_distinct_from_exhaustion_and_expires_with_observation() {
        let mut blocked = row("blocked", "codex", "work", 12.0);
        blocked["usage"]["ordinaryUsageAllowed"] = json!(false);
        let mut allowed = row("allowed", "codex", "team", 100.0);
        allowed["usage"]["ordinaryUsageAllowed"] = json!(true);
        let mut legacy = row("legacy", "codex", "legacy", 12.0);
        legacy["usage_complete"] = json!(false);
        let mut state = FleetState::new(source());
        state.update(snapshot(vec![blocked, allowed, legacy]), now());
        let view = state.view(now());
        assert_eq!(view.counts.blocked, 1);
        assert_eq!(view.counts.limit_reached, 1);
        assert_eq!(view.counts.available, 0);
        assert_eq!(view.counts.unknown, 1);
        let panel = view
            .panels
            .iter()
            .find(|p| p.account_id == "blocked")
            .unwrap();
        assert_eq!(panel.assessment.state, QuotaState::Blocked);
        assert!(panel.assessment.headroom.is_none());
        let expired = state.view(now() + Duration::hours(2));
        assert_eq!(expired.counts.blocked, 0);
        assert_eq!(expired.counts.stale, 3);
    }

    #[test]
    fn elapsed_resets_future_times_and_old_spend_counters_do_not_prove_capacity() {
        let mut elapsed = row("elapsed", "claude", "elapsed", 100.0);
        elapsed["usage"]["primary"]["resetsAt"] = json!(now());
        let mut future = row("future", "codex", "future", 0.0);
        future["fetched_at"] = json!(now() + Duration::minutes(1));
        let mut old_spend = row("old-spend", "cursor", "old-spend", 0.0);
        old_spend["usage"]["providerCost"] = json!({
            "used": 1.0, "limit": 100.0, "currencyCode":"USD",
            "updatedAt":now() - Duration::hours(2)
        });
        let mut invalid = row("invalid", "gemini", "invalid", -1.0);
        invalid["usage"]["primary"]["resetsAt"] = Value::Null;
        let data = snapshot(vec![elapsed, future, old_spend, invalid]);
        assert!(data.accounts.iter().all(|account| {
            let assessment = account.assessment(now());
            assessment.state == QuotaState::Unknown && assessment.headroom.is_none()
        }));
    }

    #[test]
    fn successful_reads_do_not_renew_observations_and_disconnect_retains_them() {
        let mut state = FleetState::new(source());
        state.update(snapshot(vec![row("a", "claude", "work", 25.0)]), now());
        assert_eq!(state.view(now()).counts.available, 1);
        let later = now() + Duration::hours(2);
        state.update(snapshot(vec![row("a", "claude", "work", 25.0)]), later);
        let view = state.view(later);
        assert!(view.connection.contains("connected"));
        assert_eq!(view.counts.available, 0);
        assert_eq!(view.counts.stale, 1);
        assert_eq!(state.oldest_observation(), Some(now()));
        state.fail(&CautError::Config("connection refused".into()));
        assert!(state.view(later).connection.contains("retaining"));
        assert_eq!(state.payloads().len(), 1);
        assert_eq!(state.oldest_observation(), Some(now()));
        assert!(state.warnings()[0].contains("connection refused"));
    }

    #[test]
    fn filtering_and_sorting_keep_distinct_stable_account_keys() {
        let mut state = FleetState::new(source());
        state.update(
            snapshot(vec![
                row("a", "claude", "same label", 80.0),
                row("b", "claude", "same label", 20.0),
                row("c", "codex", "work", 5.0),
            ]),
            now(),
        );
        let selected = state.key_at(0).unwrap().clone();
        assert_eq!(selected.id, "b");
        state.cycle_order(now());
        assert_eq!(state.position(&selected), Some(1));
        state.cycle_provider(false, now());
        assert_eq!(state.view(now()).filter, "claude");
        assert_eq!(state.payloads().len(), 2);
        state.cycle_provider(false, now());
        assert_eq!(state.view(now()).filter, "codex");
        assert_eq!(state.payloads().len(), 1);
        state.cycle_provider(true, now());
        assert_eq!(state.view(now()).filter, "claude");
    }

    #[test]
    fn headroom_order_updates_when_a_reset_passes_while_disconnected() {
        let mut elapsed = row("a", "claude", "initially best", 1.0);
        elapsed["usage"]["primary"]["resetsAt"] = json!(now() + Duration::minutes(1));
        let mut state = FleetState::new(source());
        state.update(
            snapshot(vec![elapsed, row("b", "claude", "still measured", 50.0)]),
            now(),
        );
        let selected = state.key_at(0).unwrap().clone();
        assert_eq!(selected.id, "a");
        state.fail(&CautError::Config("connection refused".into()));
        let later = now() + Duration::minutes(2);
        assert!(state.refresh_order(later));
        assert_eq!(state.key_at(0).unwrap().id, "b");
        assert_eq!(state.position(&selected), Some(1));
        assert_eq!(state.view(later).counts.unknown, 1);
        assert!(!state.refresh_order(later));
    }

    #[tokio::test]
    async fn daemon_source_reads_authenticated_accounts_and_applies_provider_filter() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/accounts"))
            .and(header("authorization", "Bearer fleet-test-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schemaVersion":"caut.v1", "accounts": [
                    row("a", "claude", "personal", 30.0),
                    row("b", "gemini", "work", 40.0)
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let token_path = temp.path().join("token");
        std::fs::write(&token_path, "fleet-test-secret").unwrap();
        let args = DashboardArgs::parse_from([
            "dashboard",
            "--daemon",
            "--provider",
            "claude",
            "--api-token-file",
            token_path.to_str().unwrap(),
        ]);
        let mut source = DaemonSource::from_args(&args).unwrap();
        source.query.host = Some(server.address().ip().to_string());
        source.query.port = Some(server.address().port());
        let response = source.fetch().await.unwrap();
        assert_eq!(response.accounts.len(), 1);
        assert_eq!(response.accounts[0].key.provider, Provider::Claude);
        server.verify().await;
    }

    #[test]
    fn dashboard_daemon_flags_enforce_source_and_instance_contracts() {
        for args in [
            vec!["dashboard", "--pid-file", "instance.json"],
            vec!["dashboard", "--api-token-file", "token"],
            vec!["dashboard", "--daemon", "--source", "oauth"],
            vec!["dashboard", "--daemon", "--interval", "0"],
        ] {
            assert!(DashboardArgs::try_parse_from(args).is_err());
        }
        let args = DashboardArgs::parse_from([
            "dashboard",
            "--daemon",
            "--pid-file",
            "instance.json",
            "--interval",
            "2",
        ]);
        let source = DaemonSource::from_args(&args).unwrap();
        assert_eq!(source.query.pid_file, Some("instance.json".into()));
        assert!(source.providers.is_none());
    }
}
