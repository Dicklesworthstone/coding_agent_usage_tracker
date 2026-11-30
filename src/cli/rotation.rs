//! Live quota-based selection for caut's named provider credentials.

use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;

use crate::cli::OutputFormat;
use crate::cli::usage::{UsageResults, fetch_token_account_usage};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::token_accounts::{ProviderTokenAccountData, TokenAccountStore};

pub(super) const DEFAULT_MIN_REMAINING: f64 = 20.0;

#[derive(Serialize)]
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

/// Order by available capacity in the tightest window, preserving the current
/// credential on ties. A cached response can never authorize a switch.
pub(super) fn ranked_accounts<'a>(
    results: &'a UsageResults,
    active: Option<&str>,
) -> Vec<Candidate<'a>> {
    let now = chrono::Utc::now();
    let max_age = std::time::Duration::from_secs(crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS);
    let mut candidates: Vec<_> = results
        .payloads
        .iter()
        .filter(|payload| {
            payload.cache.is_none()
                && (now - payload.usage.updated_at)
                    .to_std()
                    .is_ok_and(|age| age <= max_age)
        })
        .filter_map(|payload| {
            let used_percent = payload.usage.worst_used_percent()?;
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
        let selected_account = candidates
            .iter()
            .find(|candidate| candidate.account == active && candidate.qualifies(minimum))
            .or_else(|| candidates.first().filter(|candidate| candidate.qualifies(minimum)))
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
            None => format!("No account has sufficient verified headroom. Active account: {active}"),
            Some(label) if label == self.previous_account => format!("Keep active account {active}"),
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
    provider: Provider,
    before: &ProviderTokenAccountData,
    target: &str,
) -> Result<()> {
    TokenAccountStore::update(path, |store| {
        if store.get_provider(provider) != Some(before) {
            return Err(CautError::Config(
                "Token accounts changed during measurement; retry rotation".into(),
            ));
        }
        store.set_active(provider, target)
    })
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
    let active = &before.accounts[before.clamped_active_index()].label;
    let mut rotation = Rotation::decide(provider, active, minimum, &results);
    if apply
        && let Some(target) = rotation.selected_account.filter(|label| *label != active.as_str())
    {
        activate(path, provider, &before, target)?;
        rotation.applied = true;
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
        assert!(activate(&path, provider, &previous, "team").is_err());
        let stored = TokenAccountStore::load(&path).unwrap();
        assert_eq!(stored.get_active(provider).unwrap().label, "first");
        assert_eq!(
            stored.get_by_label(provider, "team").unwrap().token,
            "replacement-key"
        );
    }
}
