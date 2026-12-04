//! Opt-in automatic changes to caut's saved-token default. This path consumes
//! the monitor's admitted observations; it never fetches provider APIs itself.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::cli::args::UsageArgs;
use crate::cli::switch::AuditedSelection;
use crate::cli::usage::{UsageFetchReport, resolve_providers, saved_account_scopes};
use crate::core::fetch_plan::SourceMode;
use crate::core::models::ProviderPayload;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::config::{AutoSwitchPolicy, Config, ENV_PROVIDERS};
use crate::storage::switches::{SwitchContext, SwitchQuota};
use crate::storage::token_accounts::{ProviderTokenAccountData, TokenAccountsFile};
use crate::storage::{AppPaths, HistoryStore, SwitchTrigger, TokenAccount, TokenAccountStore};

type AccountScopes = HashMap<(Provider, String), String>;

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
    },
}

fn decide<'a>(
    provider: Provider,
    data: &'a ProviderTokenAccountData,
    scopes: &AccountScopes,
    payloads: &'a [ProviderPayload],
    policy: &AutoSwitchPolicy,
    now: DateTime<Utc>,
) -> Decision<'a> {
    if data.accounts.len() < 2 || data.active_index >= data.accounts.len() {
        return Decision::Blocked(
            "at least two saved accounts and an unambiguous active index are required",
        );
    }
    let mut ids = HashSet::new();
    let mut labels = HashSet::new();
    if data.accounts.iter().any(|account| {
        account.id.trim().is_empty()
            || !ids.insert(account.id.as_str())
            || account.label.trim().is_empty()
            || !labels.insert(account.label.trim().to_lowercase())
    }) {
        return Decision::Blocked(
            "saved account identifiers and labels must be nonempty and unique",
        );
    }
    let mut measured = Vec::new();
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
    if current.used < policy.threshold_percent {
        return Decision::Healthy;
    }
    measured.sort_by(|left, right| {
        left.used
            .total_cmp(&right.used)
            .then_with(|| left.credential.id.cmp(&right.credential.id))
    });
    let Some(target) = measured.into_iter().find(|account| {
        account.used < policy.threshold_percent
            && 100.0 - account.used >= policy.minimum_remaining_percent
    }) else {
        return Decision::Blocked("no replacement has enough fresh, verified quota headroom");
    };
    Decision::Switch { current, target }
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
            origin,
            token_path,
            history_path,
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
        let decision = decide(provider, before, &scopes, payloads, policy, Utc::now());
        let (current, target) = match decision {
            Decision::Healthy => {
                return Ok(AutomaticOutcome::new(
                    provider,
                    "healthy",
                    "the current saved account remains below its automatic switch threshold",
                ));
            }
            Decision::Blocked(reason) => {
                return Ok(AutomaticOutcome::new(provider, "blocked", reason));
            }
            Decision::Switch { current, target } => (current, target),
        };
        let selection = AuditedSelection {
            token_path,
            history_path,
            provider,
            requested_label: Some(&target.credential.label),
            context: SwitchContext {
                origin,
                operation: "automatic_rotate",
                trigger: SwitchTrigger::Threshold,
                quota: Some(SwitchQuota {
                    minimum_remaining: policy.minimum_remaining_percent,
                    from_used: Some(current.used),
                    to_remaining: Some((100.0 - target.used).max(0.0)),
                }),
            },
        };
        let blocked = Cell::new(None);
        let applied = selection.try_apply_guarded(
            |locked| self.guard(locked, &before_file, &target.credential.id, &blocked),
            |store| store.set_active(provider, &target.credential.label),
            || self.verify_evidence(&before_file, &target.credential.id, &blocked),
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
        Ok(AutomaticOutcome::new(
            provider,
            "switched",
            format!(
                "changed caut's saved default from {} to {} using verified quota headroom",
                current.credential.label, target.credential.label
            ),
        ))
    }

    fn guard(
        &self,
        locked: &TokenAccountStore,
        before: &TokenAccountsFile,
        target_id: &str,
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
        self.verify_evidence(before, target_id, blocked)
    }

    fn verify_evidence(
        &self,
        before: &TokenAccountsFile,
        target_id: &str,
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
        if !matches!(
            decide(self.provider, before, &scopes, self.payloads, self.policy, now),
            Decision::Switch { target: verified, .. } if verified.credential.id == target_id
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
    use crate::core::models::{RateWindow, UsageCacheInfo, UsageSnapshot};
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
    }

    #[test]
    fn automatic_selection_preserves_healthy_current_and_requires_replacement_headroom() {
        assert!(matches!(
            Fixture::new(89.9, 0.0).decision(),
            Decision::Healthy
        ));
        let fixture = Fixture::new(90.0, 80.0);
        let Decision::Switch { current, target } = fixture.decision() else {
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
