//! Account quota budgets evaluated from the latest saved provider measurement.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::{BudgetHealth, CostPeriod, ProviderBudgetStatus, combine_health};
use crate::core::budgets::{BudgetPriority, ResolvedBudget};
use crate::core::models::{RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::MultiAccountDb;
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuotaEvidence {
    Current,
    MissingObservation,
    MissingWindow,
    IncompleteObservation,
    Stale,
    ResetPassed,
    FutureObservation,
    InvalidMeasurement,
    HistoryUnavailable,
}

impl QuotaEvidence {
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Current => "current observation",
            Self::MissingObservation => "no saved account observation",
            Self::MissingWindow => "no matching quota window in the latest observation",
            Self::IncompleteObservation => "legacy observation lacks model quota details",
            Self::Stale => "observation is stale",
            Self::ResetPassed => "reported quota reset has passed",
            Self::FutureObservation => "observation is dated in the future",
            Self::InvalidMeasurement => "invalid observed quota percentage",
            Self::HistoryUnavailable => "account history is unreadable",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaBudgetStatus {
    pub period: CostPeriod,
    pub limit_percent: f64,
    pub limit_source: BudgetPriority,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    pub source: Option<String>,
    pub observed_at: Option<DateTime<Utc>>,
    pub window_minutes: i32,
    pub window: Option<&'static str>,
    pub scope: Option<String>,
    pub kind: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_used_percent: Option<f64>,
    pub reached_threshold_percent: Option<u8>,
    pub evidence: QuotaEvidence,
    pub health: BudgetHealth,
}

#[derive(Default)]
struct Observation {
    account_id: Option<String>,
    label: Option<String>,
    source: Option<String>,
    usage: Option<UsageSnapshot>,
    complete: bool,
    issue: Option<String>,
}

impl Observation {
    fn budget_status(
        &self,
        period: CostPeriod,
        minutes: i32,
        limit: f64,
        source: Option<BudgetPriority>,
    ) -> QuotaBudgetStatus {
        QuotaBudgetStatus {
            period,
            limit_percent: limit,
            limit_source: source.unwrap_or(BudgetPriority::Global),
            account_id: self.account_id.clone(),
            account_label: self.label.clone(),
            source: self.source.clone(),
            observed_at: self.usage.as_ref().map(|usage| usage.updated_at),
            window_minutes: minutes,
            window: None,
            scope: None,
            kind: None,
            resets_at: None,
            observed_used_percent: None,
            reached_threshold_percent: None,
            evidence: if self.issue.is_some() {
                QuotaEvidence::HistoryUnavailable
            } else if self.usage.is_some() {
                QuotaEvidence::MissingWindow
            } else {
                QuotaEvidence::MissingObservation
            },
            health: BudgetHealth::Unknown,
        }
    }
}

fn observations(path: &Path, provider: Provider) -> Result<Vec<Observation>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let db_error = |err| CautError::Other(anyhow::anyhow!("read quota history: {err}"));
    let mut conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
    let tx = conn.transaction().map_err(db_error)?;
    let registry: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='accounts')",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !registry {
        return Ok(Vec::new());
    }
    let db = MultiAccountDb::new(&tx);
    let mut observations = Vec::new();
    for account in db.list_accounts(Some(provider.cli_name()))? {
        let mut observation = Observation {
            account_id: Some(account.id.clone()),
            label: account.label,
            ..Observation::default()
        };
        let latest = db.get_latest_snapshot(&account.id).and_then(|row| {
            let Some(row) = row else { return Ok(None) };
            if row.provider != provider.cli_name() {
                return Err(CautError::Config(
                    "Account observation has a different provider".into(),
                ));
            }
            observation.source = Some(row.source);
            db.get_usage_snapshot(row.id)
        });
        match latest {
            Ok(Some(stored)) => {
                observation.usage = Some(stored.usage);
                observation.complete = stored.complete;
            }
            Ok(None) => {}
            Err(error) => observation.issue = Some(error.to_string()),
        }
        observations.push(observation);
    }
    Ok(observations)
}

pub(super) fn apply(
    report: &mut ProviderBudgetStatus,
    budget: &ResolvedBudget,
    path: &Path,
    now: DateTime<Utc>,
) {
    let limits = [
        (
            CostPeriod::Daily,
            1_440,
            budget.limits.daily_usage_percent,
            budget.sources.daily_usage_percent,
        ),
        (
            CostPeriod::Weekly,
            10_080,
            budget.limits.weekly_usage_percent,
            budget.sources.weekly_usage_percent,
        ),
    ];
    if limits.iter().all(|(_, _, limit, _)| limit.is_none()) {
        return;
    }
    report.source = if report.budgets.is_empty() {
        "usageHistory"
    } else {
        "localResponseLogsAndUsageHistory"
    };
    let observations = match observations(path, budget.provider) {
        Ok(rows) if !rows.is_empty() => rows,
        Ok(_) => vec![Observation::default()],
        Err(error) => vec![Observation {
            issue: Some(error.to_string()),
            ..Observation::default()
        }],
    };
    for observation in observations {
        if let Some(issue) = &observation.issue {
            report.issues.push(issue.clone());
        }
        for (period, minutes, limit, source) in limits {
            let Some(limit) = limit else { continue };
            let base = observation.budget_status(period, minutes, limit, source);
            let Some(usage) = &observation.usage else {
                report.quota_budgets.push(base);
                continue;
            };
            let slots = [
                ("primary", usage.primary.as_ref()),
                ("secondary", usage.secondary.as_ref()),
                ("tertiary", usage.tertiary.as_ref()),
            ];
            let meters = slots
                .into_iter()
                .filter_map(|(slot, meter)| meter.map(|meter| (slot, None, None, meter)))
                .chain(usage.scoped.iter().map(|scope| {
                    (
                        "scoped",
                        Some(scope.label.as_str()),
                        scope.kind.as_deref(),
                        &scope.window,
                    )
                }));
            let before = report.quota_budgets.len();
            for (slot, scope, kind, meter) in
                meters.filter(|(_, _, _, meter)| meter.window_minutes == Some(minutes))
            {
                let mut status = base.clone();
                status.window = Some(slot);
                status.scope = scope.map(str::to_owned);
                status.kind = kind.map(str::to_owned);
                status.measure(
                    meter,
                    usage.updated_at,
                    now,
                    &budget.limits.alert_at_percent,
                );
                report.quota_budgets.push(status);
            }
            if report.quota_budgets.len() == before {
                report.quota_budgets.push(base);
            } else if !observation.complete {
                report.quota_budgets.push(QuotaBudgetStatus {
                    evidence: QuotaEvidence::IncompleteObservation,
                    ..base
                });
            }
        }
    }
    report.health = combine_health(
        std::iter::once(report.health).chain(report.quota_budgets.iter().map(|row| row.health)),
    );
}

impl QuotaBudgetStatus {
    fn measure(
        &mut self,
        meter: &RateWindow,
        observed_at: DateTime<Utc>,
        now: DateTime<Utc>,
        thresholds: &[u8],
    ) {
        let used = meter.used_percent;
        self.observed_used_percent = used.is_finite().then_some(used);
        self.resets_at = meter.resets_at;
        self.evidence = if !(0.0..=100.0).contains(&used) {
            QuotaEvidence::InvalidMeasurement
        } else if observed_at > now {
            QuotaEvidence::FutureObservation
        } else if meter.resets_at.is_some_and(|reset| reset <= now) {
            QuotaEvidence::ResetPassed
        } else if (now - observed_at)
            .to_std()
            .is_ok_and(|age| age.as_secs() > DEFAULT_OFFLINE_TTL_SECS)
        {
            QuotaEvidence::Stale
        } else {
            QuotaEvidence::Current
        };
        if self.evidence != QuotaEvidence::Current {
            return;
        }
        self.reached_threshold_percent = thresholds
            .iter()
            .copied()
            .filter(|&threshold| {
                self.limit_percent > 0.0
                    && used >= self.limit_percent * (f64::from(threshold) / 100.0)
            })
            .max();
        self.health = if used > 0.0 && used >= self.limit_percent {
            BudgetHealth::Exceeded
        } else if self.reached_threshold_percent.is_some() {
            BudgetHealth::Warning
        } else {
            BudgetHealth::Ok
        };
    }
}
