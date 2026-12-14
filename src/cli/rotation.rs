//! Live quota-based selection for caut's named provider credentials.

pub(super) mod automatic;

use std::collections::HashSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::cli::usage::{
    UsageResults, fetch_token_account_usage, refresh_prompt_cache, saved_account_scopes,
};
use crate::core::models::UsageSnapshot;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::config::Config;
use crate::storage::switches::{SwitchContext, SwitchQuota};
use crate::storage::token_accounts::{ProviderTokenAccountData, TokenAccountStore};
use crate::storage::{AppPaths, SwitchTrigger};

pub(super) const DEFAULT_MIN_REMAINING: f64 = 20.0;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Candidate<'a> {
    pub account: &'a str,
    pub remaining_percent: f64,
    #[serde(skip)]
    pub used_percent: f64,
}

impl Candidate<'_> {
    pub(super) fn qualifies(&self, minimum: f64) -> bool {
        self.remaining_percent > 0.0 && self.remaining_percent >= minimum
    }
}

/// Switching requires every measured constraint to still describe its current period.
/// An absent reset is allowed for providers that only report utilization.
fn live_used_percent(usage: &UsageSnapshot, now: DateTime<Utc>) -> Option<f64> {
    let max_age = std::time::Duration::from_secs(crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS);
    let fresh = |at: DateTime<Utc>| (now - at).to_std().is_ok_and(|age| age <= max_age);
    if usage.ordinary_usage_allowed == Some(false) || !fresh(usage.updated_at) {
        return None;
    }
    let mut windows = [
        usage.primary.as_ref(),
        usage.secondary.as_ref(),
        usage.tertiary.as_ref(),
    ]
    .into_iter()
    .flatten()
    .chain(usage.scoped.iter().map(|scope| &scope.window));
    if windows.any(|window| {
        !window.used_percent.is_finite()
            || window.used_percent < 0.0
            || window.resets_at.is_some_and(|reset| reset <= now)
    }) {
        return None;
    }
    if let Some(cost) = &usage.provider_cost {
        if !cost.limit.is_finite() || cost.limit < 0.0 {
            return None;
        }
        if cost.limit > 0.0
            && (!cost.used.is_finite()
                || cost.used < 0.0
                || !fresh(cost.updated_at)
                || cost.resets_at.is_some_and(|reset| reset <= now))
        {
            return None;
        }
    }
    usage.worst_used_percent()
}

/// Order by available capacity in the tightest window, preserving the current
/// credential on ties. A cached response can never authorize a switch.
pub(super) fn ranked_accounts<'a>(
    results: &'a UsageResults,
    active: Option<&str>,
) -> Vec<Candidate<'a>> {
    let now = Utc::now();
    let mut candidates: Vec<_> = results
        .payloads
        .iter()
        .filter(|payload| payload.cache.is_none())
        .filter_map(|payload| {
            let used_percent = live_used_percent(&payload.usage, now)?;
            Some(Candidate {
                account: payload.account.as_deref()?,
                remaining_percent: (100.0 - used_percent).max(0.0),
                used_percent,
            })
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.remaining_percent
            .total_cmp(&a.remaining_percent)
            .then_with(|| (Some(b.account) == active).cmp(&(Some(a.account) == active)))
            .then_with(|| a.account.cmp(b.account))
    });
    candidates
}

/// Keep a qualifying active account before choosing the best ranked spare.
/// Both saved-default rotation and process-scoped native launches use this rule.
pub(super) fn preferred_account<'a>(
    candidates: &[Candidate<'a>],
    active: Option<&str>,
    minimum: f64,
) -> Option<Candidate<'a>> {
    candidates
        .iter()
        .find(|candidate| Some(candidate.account) == active && candidate.qualifies(minimum))
        .or_else(|| {
            candidates
                .first()
                .filter(|candidate| candidate.qualifies(minimum))
        })
        .copied()
}

pub(super) async fn observe(
    provider: Provider,
    path: &Path,
) -> Result<(ProviderTokenAccountData, UsageResults)> {
    if !provider.supports_token_accounts() {
        return Err(CautError::Config(format!(
            "{} does not support token accounts",
            provider.cli_name()
        )));
    }
    let store = TokenAccountStore::load(path)?;
    let data = store
        .get_provider(provider)
        .filter(|data| !data.accounts.is_empty())
        .ok_or_else(|| {
            CautError::Config(format!(
                "No token accounts are configured for {}",
                provider.cli_name()
            ))
        })?;
    let mut labels = HashSet::new();
    if data.accounts.iter().any(|account| {
        account.label.trim().is_empty() || !labels.insert(account.label.trim().to_lowercase())
    }) {
        return Err(CautError::Config(
            "Account labels must be nonempty and unique to compare credentials".into(),
        ));
    }
    let before = data.clone();
    let results = fetch_token_account_usage(provider, store).await?;
    Ok((before, results))
}

pub(super) fn reload_unchanged_accounts(
    provider: Provider,
    path: &Path,
    before: &ProviderTokenAccountData,
) -> Result<(ProviderTokenAccountData, TokenAccountStore)> {
    let store = TokenAccountStore::load(path)?;
    let changed = || {
        CautError::Config(format!(
            "Saved {} accounts changed during measurement; retry the selection",
            provider.display_name(),
        ))
    };
    let current = store.get_provider(provider).ok_or_else(changed)?;
    // Resolved native credentials are intentionally skipped by serialization.
    // Every saved field, including active selection and profile pins, must stay
    // identical before a replacement credential can authorize an action.
    if serde_json::to_value(current)? != serde_json::to_value(before)? {
        return Err(changed());
    }
    let mut ids = HashSet::new();
    if current
        .accounts
        .iter()
        .any(|account| account.id.trim().is_empty() || !ids.insert(account.id.as_str()))
    {
        return Err(CautError::Config(
            "Saved account identifiers must be nonempty and unique to authorize selection".into(),
        ));
    }
    Ok((current.clone(), store))
}

fn verified_rotation_accounts(
    provider: Provider,
    path: &Path,
    before: &ProviderTokenAccountData,
    results: &UsageResults,
) -> Result<ProviderTokenAccountData> {
    let (current, store) = reload_unchanged_accounts(provider, path, before)?;
    let args = UsageArgs {
        provider: Some(provider.cli_name().into()),
        all_accounts: true,
        ..UsageArgs::default()
    };
    let scopes = saved_account_scopes(&args, &Config::load_for_invocation()?, store)?;
    let mut seen = HashSet::new();
    if results
        .payloads
        .iter()
        .filter(|payload| payload.cache.is_none())
        .any(|payload| {
            let Some(id) = payload.selected_account_id.as_ref() else {
                return true;
            };
            payload.provider != provider.cli_name()
                || !seen.insert(id.as_str())
                || scopes
                    .get(&(provider, id.clone()))
                    .is_none_or(|scope| payload.observation_scope.as_ref() != Some(scope))
                || !current.accounts.iter().any(|account| {
                    account.id == *id && payload.account.as_deref() == Some(account.label.as_str())
                })
        })
        || current
            .accounts
            .iter()
            .zip(&before.accounts)
            .any(|(account, original)| {
                account.credential() != original.credential() && !seen.contains(account.id.as_str())
            })
    {
        return Err(CautError::Config(
            "Saved credentials or source policy changed after measurement; retry rotation".into(),
        ));
    }
    Ok(current)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Rotation<'a> {
    provider: &'static str,
    previous_account: &'a str,
    selected_account: Option<&'a str>,
    min_remaining_percent: f64,
    applied: bool,
    candidates: Vec<Candidate<'a>>,
    errors: &'a [String],
}

impl<'a> Rotation<'a> {
    fn decide(
        provider: Provider,
        active: &'a str,
        minimum: f64,
        results: &'a UsageResults,
    ) -> Self {
        let candidates = ranked_accounts(results, Some(active));
        let selected_account = preferred_account(&candidates, Some(active), minimum)
            .map(|candidate| candidate.account);
        Self {
            provider: provider.cli_name(),
            previous_account: active,
            selected_account,
            min_remaining_percent: minimum,
            applied: false,
            candidates,
            errors: &results.errors,
        }
    }

    fn print(&self, format: OutputFormat, pretty: bool) -> Result<()> {
        if format == OutputFormat::Json {
            let output = if pretty {
                serde_json::to_string_pretty(self)?
            } else {
                serde_json::to_string(self)?
            };
            println!("{output}");
            return Ok(());
        }
        let markdown = format == OutputFormat::Md;
        let active = safe_text(self.previous_account, markdown);
        let description = match self.selected_account {
            None => {
                format!("No account has sufficient verified headroom. Active account: {active}")
            }
            Some(label) if label == self.previous_account => {
                format!("Keep active account {active}")
            }
            Some(label) => {
                let verb = if self.applied {
                    "Switched"
                } else {
                    "Would switch"
                };
                format!("{verb} from {active} to {}", safe_text(label, markdown))
            }
        };
        println!("{}: {description}", self.provider);
        for candidate in &self.candidates {
            println!(
                "- {}: {:.1}% left in its tightest limit",
                safe_text(candidate.account, markdown),
                candidate.remaining_percent
            );
        }
        for error in self.errors {
            eprintln!("{}", safe_text(error, false));
        }
        Ok(())
    }
}

fn activate(
    path: &Path,
    history_path: &Path,
    provider: Provider,
    before: &ProviderTokenAccountData,
    target: &str,
    quota: Option<SwitchQuota>,
    after_switch: impl FnOnce(),
) -> Result<bool> {
    let verify = |store: &TokenAccountStore| {
        if store.get_provider(provider) == Some(before) {
            Ok(())
        } else {
            Err(CautError::Config(
                "Token accounts changed during measurement; retry rotation".into(),
            ))
        }
    };
    if before
        .accounts
        .get(before.clamped_active_index())
        .is_some_and(|a| a.label == target)
    {
        // Account writers replace atomically. A read verifies this no-op without
        // changing the token file, its timestamp, the lock file or the prompt.
        verify(&TokenAccountStore::load(path)?)?;
        return Ok(false);
    }
    super::switch::AuditedSelection {
        token_path: path,
        history_path,
        provider,
        requested_label: Some(target),
        context: SwitchContext {
            origin: "cli",
            operation: "rotate",
            trigger: SwitchTrigger::Threshold,
            quota,
        },
    }
    .apply(
        |store| {
            verify(store)?;
            store.set_active(provider, target)
        },
        after_switch,
    )?;
    Ok(true)
}

pub(super) async fn execute(
    provider: &str,
    minimum: f64,
    apply: bool,
    format: OutputFormat,
    pretty: bool,
    path: &Path,
) -> Result<()> {
    if !(0.0..=100.0).contains(&minimum) {
        return Err(CautError::Config(
            "--min-remaining must be between 0 and 100".into(),
        ));
    }
    let provider = Provider::from_cli_name(provider)?;
    let (before, results) = observe(provider, path).await?;
    let before = if apply {
        verified_rotation_accounts(provider, path, &before, &results)?
    } else {
        before
    };
    let active = &before.accounts[before.clamped_active_index()].label;
    let mut rotation = Rotation::decide(provider, active, minimum, &results);
    if apply && let Some(target) = rotation.selected_account {
        let selected = results
            .payloads
            .iter()
            .find(|payload| payload.cache.is_none() && payload.account.as_deref() == Some(target))
            .ok_or_else(|| {
                CautError::Config("Selected credential has no live observation".into())
            })?;
        let credential = before
            .accounts
            .iter()
            .find(|account| account.label == target)
            .ok_or_else(|| {
                CautError::Config("Selected credential is no longer configured".into())
            })?;
        let prompt = crate::cli::prompt::ProviderPromptData::from_observation(
            selected,
            Some((&credential.id, credential.credential())),
        );
        let quota = SwitchQuota {
            minimum_remaining: minimum,
            from_used: rotation
                .candidates
                .iter()
                .find(|candidate| candidate.account == active)
                .map(|candidate| candidate.used_percent),
            to_remaining: rotation
                .candidates
                .iter()
                .find(|candidate| candidate.account == target)
                .map(|candidate| candidate.remaining_percent),
            forecast: None,
        };
        rotation.applied = activate(
            path,
            &AppPaths::new().history_db_file(),
            provider,
            &before,
            target,
            Some(quota),
            || {
                refresh_prompt_cache(std::slice::from_ref(&prompt));
            },
        )?;
    }
    rotation.print(format, pretty)?;
    if rotation.selected_account.is_none() {
        return Err(CautError::ProviderUnavailable {
            provider: provider.cli_name().to_string(),
            message: "No saved credential meets the requested minimum with live quota data".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::TokenAccount;

    #[test]
    fn keeps_a_healthy_active_account_and_excludes_old_measurements() {
        let now = chrono::Utc::now();
        let sample = |name, used: f64, at| {
            serde_json::from_value(serde_json::json!({
                "provider": "codex", "source": "oauth", "account": name,
                "usage": {"updatedAt": at, "primary": {"usedPercent": used}}
            }))
            .unwrap()
        };
        let results = UsageResults {
            payloads: vec![
                sample("working", 79.0, now),
                sample("spare", 1.0, now),
                sample("expired", 0.0, now - chrono::Duration::hours(2)),
            ],
            errors: Vec::new(),
        };
        let plan = Rotation::decide(Provider::Codex, "working", 20.0, &results);
        assert_eq!(plan.selected_account, Some("working"));
        assert_eq!(plan.candidates.len(), 2);
        assert_eq!(plan.candidates[0].account, "spare");
    }

    #[test]
    fn ordinary_access_denial_excludes_even_an_idle_account() {
        let now = Utc::now();
        let mut usage = UsageSnapshot::new(crate::core::models::RateWindow::new(0.0));
        usage.updated_at = now;
        assert_eq!(live_used_percent(&usage, now), Some(0.0));
        usage.ordinary_usage_allowed = Some(false);
        assert_eq!(live_used_percent(&usage, now), None);
        usage.ordinary_usage_allowed = Some(true);
        assert_eq!(live_used_percent(&usage, now), Some(0.0));
    }

    #[test]
    fn expired_standard_or_scoped_period_cannot_authorize_rotation() {
        use crate::core::models::{RateWindow, ScopedWindow};

        let now = Utc::now();
        let mut usage = UsageSnapshot::new(RateWindow::new(10.0));
        usage.updated_at = now;
        assert_eq!(live_used_percent(&usage, now), Some(10.0));
        let mut weekly = RateWindow::new(35.0);
        weekly.resets_at = Some(now);
        usage.secondary = Some(weekly.clone());
        assert_eq!(live_used_percent(&usage, now), None);
        usage.secondary = None;
        usage.scoped.push(ScopedWindow {
            label: "team model".into(),
            kind: None,
            severity: None,
            is_active: false,
            window: weekly,
        });
        assert_eq!(live_used_percent(&usage, now), None);
        usage.scoped[0].window.resets_at = Some(now + chrono::Duration::minutes(5));
        assert_eq!(live_used_percent(&usage, now), Some(35.0));
    }

    #[test]
    fn capped_spend_must_be_current_even_when_rate_windows_are_fresh() {
        use crate::core::models::{ProviderCostSnapshot, RateWindow};

        let now = Utc::now();
        let mut usage = UsageSnapshot::new(RateWindow::new(10.0));
        usage.updated_at = now;
        let mut cost = ProviderCostSnapshot {
            used: 8.0,
            limit: 10.0,
            currency_code: "USD".into(),
            period: None,
            resets_at: None,
            updated_at: now,
        };
        for at in [
            now - chrono::Duration::hours(2),
            now + chrono::Duration::seconds(1),
        ] {
            cost.updated_at = at;
            usage.provider_cost = Some(cost.clone());
            assert_eq!(live_used_percent(&usage, now), None);
        }
        cost.updated_at = now;
        usage.provider_cost = Some(cost.clone());
        assert_eq!(live_used_percent(&usage, now), Some(80.0));
        cost.resets_at = Some(now);
        usage.provider_cost = Some(cost.clone());
        assert_eq!(live_used_percent(&usage, now), None);
        cost.limit = 0.0;
        usage.provider_cost = Some(cost);
        assert_eq!(live_used_percent(&usage, now), Some(10.0));
    }

    #[test]
    fn switch_rotation_persists_only_selected_quota_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let history_path = dir.path().join("history.db");
        let provider = Provider::Codex;
        let before = TokenAccountStore::update(&path, |store| {
            store.add(
                provider,
                TokenAccount::new("personal", "private-personal-key"),
            )?;
            store.add(provider, TokenAccount::new("team", "private-team-key"))?;
            Ok(store.get_provider(provider).unwrap().clone())
        })
        .unwrap();
        let quota = SwitchQuota {
            minimum_remaining: 20.0,
            from_used: Some(95.0),
            to_remaining: Some(70.0),
            forecast: None,
        };
        assert!(
            activate(
                &path,
                &history_path,
                provider,
                &before,
                "team",
                Some(quota),
                || {}
            )
            .unwrap()
        );
        let history = crate::storage::HistoryStore::open_read_only(&history_path)
            .unwrap()
            .unwrap();
        let now = chrono::Utc::now();
        let events = history
            .switch_history()
            .list(&crate::storage::switches::SwitchFilter {
                provider: Some(provider),
                since: now - chrono::Duration::hours(1),
                until: now,
                limit: 100,
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trigger, "threshold");
        assert_eq!(events[0].operation, "rotate");
        assert_eq!(events[0].status, "succeeded");
        let document = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(document["quota"]["minimumRemainingPercent"], 20.0);
        assert_eq!(document["quota"]["fromUsedPercent"], 95.0);
        assert_eq!(document["quota"]["toRemainingPercent"], 70.0);
        assert!(!document.to_string().contains("private-"));
    }

    #[test]
    fn switch_checks_the_measured_credentials_under_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let provider = Provider::Codex;
        let previous = TokenAccountStore::update(&path, |store| {
            store.add(provider, TokenAccount::new("first", "first-key"))?;
            store.add(provider, TokenAccount::new("team", "original-key"))?;
            Ok(store.get_provider(provider).unwrap().clone())
        })
        .unwrap();
        TokenAccountStore::update(&path, |store| {
            store.remove(provider, "team")?;
            store.add(provider, TokenAccount::new("team", "replacement-key"))
        })
        .unwrap();
        assert!(
            activate(
                &path,
                &dir.path().join("history.db"),
                provider,
                &previous,
                "team",
                None,
                || panic!("changed credential")
            )
            .is_err()
        );
        assert!(
            activate(
                &path,
                &dir.path().join("history.db"),
                provider,
                &previous,
                "first",
                None,
                || panic!("invalid no-op")
            )
            .is_err()
        );
        let stored = TokenAccountStore::load(&path).unwrap();
        assert_eq!(stored.get_active(provider).unwrap().label, "first");
        assert_eq!(
            stored.get_by_label(provider, "team").unwrap().token,
            "replacement-key"
        );
    }
}
