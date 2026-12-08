//! Calendar cost budgets backed by deduplicated local response usage.
//!
//! Provider quotas, subscription fees and unpriced models are never converted
//! into guessed spend. Known costs remain useful lower bounds when coverage is
//! incomplete; only complete observations can prove a budget is below its limit.

mod quota;
pub use quota::{QuotaBudgetStatus, QuotaEvidence};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::{DateTime, Datelike, Duration, FixedOffset, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::core::budgets::{
    BudgetFileConfig, BudgetLimits, BudgetPriority, ProviderBudgetConfig, ResolvedBudget,
    resolve_budget,
};
use crate::core::pricing::PricingTable;
use crate::core::provider::Provider;
#[cfg(test)]
use crate::core::session_logs::scan_directories;
use crate::core::session_logs::{
    CostObservations, SessionResponse, claude_config_dirs, codex_config_dir, gemini_config_dir,
    scan_directories_retained,
};
use crate::error::{CautError, Result};

pub const BUDGET_NOTE: &str = "Costs are API-rate estimates from local Claude/Codex/Gemini response logs and retained usage receipts, \
    not subscription bills. Global limits are per-provider defaults; aggregate limits cover \
    the combined spend of their configured providers, regardless of report filters. Missing logs, \
    undated responses and unknown prices cannot prove that spending is within budget. Forecasts \
    extrapolate the period average after at least one hour between priced responses. They assume \
    available receipts cover the whole period and future spending continues at that average; \
    forecasts do not change measured budget health or checks.";

pub const STARTER_BUDGET_CONFIG: &str = r#"# Cost budgets for locally recorded Claude, Codex and Gemini responses.
# These are API-rate estimates, not subscription invoices.
# Global limits are inherited separately by each provider.
# Aggregate limits cover the combined spend of explicitly selected providers.
# Uncomment limits and set amounts appropriate for your work.

[settings]
timezone = "local"       # "local", "utc" or an IANA name such as "America/New_York"
week_starts_on = "monday" # "monday" or "sunday"

# [global]
# daily_cost_usd = 10.0
# weekly_cost_usd = 50.0
# monthly_cost_usd = 150.0
# alert_at_percent = [50, 75, 90]

# [aggregate]
# providers = ["claude", "codex"]
# monthly_cost_usd = 100.0
# alert_at_percent = [50, 75, 90]

# [claude]
# weekly_usage_percent = 80.0
# monthly_cost_usd = 75.0

# [claude.override]
# daily_cost_usd = 5.0

# [codex]
# monthly_cost_usd = 75.0

# [gemini]
# monthly_cost_usd = 75.0
"#;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetTimezone {
    #[default]
    Local,
    Utc,
    #[serde(untagged)]
    Named(chrono_tz::Tz),
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WeekStart {
    #[default]
    Monday,
    Sunday,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSettings {
    pub timezone: BudgetTimezone,
    pub week_starts_on: WeekStart,
}

/// One spending limit shared by an explicit set of providers.
#[derive(Debug, Clone)]
pub struct AggregateBudgetConfiguration {
    pub providers: Vec<Provider>,
    pub limits: BudgetLimits,
}

/// Validated budget file, including the calendar used for all period boundaries.
#[derive(Debug, Clone, Default)]
pub struct BudgetConfiguration {
    pub budgets: BudgetFileConfig,
    pub settings: BudgetSettings,
    pub aggregate: Option<AggregateBudgetConfiguration>,
}

impl BudgetConfiguration {
    /// Read either [claude] or [providers.claude], rejecting unknown keys,
    /// duplicate provider aliases and invalid numeric limits.
    ///
    /// # Errors
    /// Returns an error for malformed TOML or unsupported configuration.
    pub fn parse(source: &str) -> Result<Self> {
        let document: toml::Value = toml::from_str(source)
            .map_err(|error| CautError::Config(format!("Invalid budget configuration: {error}")))?;
        let table = document
            .as_table()
            .ok_or_else(|| CautError::Config("Budget configuration must be a TOML table".into()))?;
        let mut result = Self::default();
        for (name, value) in table {
            match name.as_str() {
                "settings" => {
                    result.settings = value.clone().try_into().map_err(|error| {
                        CautError::Config(format!(
                            "Invalid budget settings (expected local, utc or an IANA time zone for timezone): {error}"
                        ))
                    })?;
                }
                "global" => result.budgets.global = Some(parse_limits(value, "global")?),
                "aggregate" => result.aggregate = Some(parse_aggregate(value)?),
                "providers" => {
                    let providers = value.as_table().ok_or_else(|| {
                        CautError::Config("budgets.providers must be a table".into())
                    })?;
                    for (provider, limits) in providers {
                        result.add_provider(provider, limits)?;
                    }
                }
                _ => result.add_provider(name, value)?,
            }
        }
        Ok(result)
    }

    fn add_provider(&mut self, name: &str, value: &toml::Value) -> Result<()> {
        let provider = Provider::from_cli_name(name)
            .map_err(|_| CautError::Config(format!("Unknown budget provider '{name}'")))?;
        let table = value
            .as_table()
            .ok_or_else(|| CautError::Config(format!("Budget section '{name}' must be a table")))?;
        let mut limits = table.clone();
        let override_limits = limits
            .remove("override")
            .map(|value| parse_limits(&value, &format!("{name}.override")))
            .transpose()?;
        let config = ProviderBudgetConfig {
            limits: parse_limits(&toml::Value::Table(limits), name)?,
            override_limits,
        };
        if self
            .budgets
            .providers
            .insert(provider.cli_name().to_string(), config)
            .is_some()
        {
            return Err(CautError::Config(format!(
                "Duplicate budget configuration for {}; use either [{name}] or [providers.{name}]",
                provider.cli_name()
            )));
        }
        Ok(())
    }
}

fn parse_aggregate(value: &toml::Value) -> Result<AggregateBudgetConfiguration> {
    let mut table = value
        .as_table()
        .cloned()
        .ok_or_else(|| CautError::Config("Budget section 'aggregate' must be a table".into()))?;
    let names = table
        .remove("providers")
        .and_then(|value| value.as_array().cloned())
        .filter(|names| !names.is_empty())
        .ok_or_else(|| {
            CautError::Config(
                "aggregate.providers must be a nonempty array of provider names".into(),
            )
        })?;
    let mut providers = Vec::new();
    for name in names {
        let name = name.as_str().ok_or_else(|| {
            CautError::Config("aggregate.providers must contain only provider names".into())
        })?;
        let provider = Provider::from_cli_name(name)
            .map_err(|_| CautError::Config(format!("Unknown aggregate provider '{name}'")))?;
        if providers.contains(&provider) {
            return Err(CautError::Config(format!(
                "Duplicate aggregate provider '{}'",
                provider.cli_name()
            )));
        }
        providers.push(provider);
    }
    providers.sort_unstable_by_key(|provider| provider.cli_name());
    let limits = parse_limits(&toml::Value::Table(table), "aggregate")?;
    if !has_cost_limits(&limits)
        || limits.daily_usage_percent.is_some()
        || limits.weekly_usage_percent.is_some()
        || limits.daily_credits.is_some()
    {
        return Err(CautError::Config(
            "aggregate requires at least one dollar cost limit and cannot combine provider quota percentages or credits".into(),
        ));
    }
    Ok(AggregateBudgetConfiguration { providers, limits })
}

fn parse_limits(value: &toml::Value, section: &str) -> Result<BudgetLimits> {
    const FIELDS: &[&str] = &[
        "daily_cost_usd",
        "weekly_cost_usd",
        "monthly_cost_usd",
        "daily_usage_percent",
        "weekly_usage_percent",
        "daily_credits",
        "alert_at_percent",
    ];
    let table = value
        .as_table()
        .ok_or_else(|| CautError::Config(format!("Budget section '{section}' must be a table")))?;
    for field in table.keys() {
        if !FIELDS.contains(&field.as_str()) {
            return Err(CautError::Config(format!(
                "Unknown budget setting '{section}.{field}'"
            )));
        }
    }
    let limits: BudgetLimits = value.clone().try_into().map_err(|error| {
        CautError::Config(format!("Invalid budget section '{section}': {error}"))
    })?;
    for (field, amount, maximum) in [
        ("daily_cost_usd", limits.daily_cost_usd, None),
        ("weekly_cost_usd", limits.weekly_cost_usd, None),
        ("monthly_cost_usd", limits.monthly_cost_usd, None),
        ("daily_credits", limits.daily_credits, None),
        (
            "daily_usage_percent",
            limits.daily_usage_percent,
            Some(100.0),
        ),
        (
            "weekly_usage_percent",
            limits.weekly_usage_percent,
            Some(100.0),
        ),
    ] {
        if let Some(amount) = amount
            && (!amount.is_finite() || amount < 0.0 || maximum.is_some_and(|max| amount > max))
        {
            return Err(CautError::Config(format!(
                "Invalid {section}.{field}: limits must be finite and nonnegative; percentage limits cannot exceed 100"
            )));
        }
    }
    if limits
        .alert_at_percent
        .iter()
        .any(|value| !(1..=100).contains(value))
    {
        return Err(CautError::Config(format!(
            "{section}.alert_at_percent must contain percentages between 1 and 100"
        )));
    }
    Ok(limits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CostPeriod {
    Daily,
    Weekly,
    Monthly,
}

impl CostPeriod {
    const ALL: [Self; 3] = [Self::Daily, Self::Weekly, Self::Monthly];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }
}

/// Calendar boundaries retain their actual UTC offsets for reset display.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetPeriod {
    pub period: CostPeriod,
    pub start_inclusive: DateTime<FixedOffset>,
    pub resets_at: DateTime<FixedOffset>,
}

impl BudgetPeriod {
    fn current(kind: CostPeriod, settings: &BudgetSettings, now: DateTime<Utc>) -> Result<Self> {
        let date = match settings.timezone {
            BudgetTimezone::Local => now.with_timezone(&Local).date_naive(),
            BudgetTimezone::Utc => now.date_naive(),
            BudgetTimezone::Named(zone) => now.with_timezone(&zone).date_naive(),
        };
        let start = match kind {
            CostPeriod::Daily => date,
            CostPeriod::Weekly => {
                let days = match settings.week_starts_on {
                    WeekStart::Monday => date.weekday().num_days_from_monday(),
                    WeekStart::Sunday => date.weekday().num_days_from_sunday(),
                };
                date.checked_sub_signed(Duration::days(i64::from(days)))
                    .ok_or_else(|| {
                        CautError::Config("Budget week is outside the date range".into())
                    })?
            }
            CostPeriod::Monthly => date
                .with_day(1)
                .ok_or_else(|| CautError::Config("Cannot determine budget month".into()))?,
        };
        let next = match kind {
            CostPeriod::Daily => start.succ_opt(),
            CostPeriod::Weekly => start.checked_add_signed(Duration::days(7)),
            CostPeriod::Monthly => {
                let (year, month) = if start.month() == 12 {
                    (start.year().checked_add(1), 1)
                } else {
                    (Some(start.year()), start.month() + 1)
                };
                year.and_then(|year| NaiveDate::from_ymd_opt(year, month, 1))
            }
        }
        .ok_or_else(|| CautError::Config("Budget reset is outside the date range".into()))?;
        Ok(Self {
            period: kind,
            start_inclusive: calendar_midnight(start, settings.timezone)?,
            resets_at: calendar_midnight(next, settings.timezone)?,
        })
    }
}

fn calendar_midnight(date: NaiveDate, timezone: BudgetTimezone) -> Result<DateTime<FixedOffset>> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| CautError::Config(format!("Invalid budget boundary {date}")))?;
    match timezone {
        BudgetTimezone::Utc => Ok(midnight.and_utc().fixed_offset()),
        // Use the first occurrence of a repeated midnight, or the first valid
        // instant after a gap. Consecutive periods share the same boundary.
        BudgetTimezone::Named(zone) => zone
            .from_local_datetime(&midnight)
            .earliest()
            .or_else(|| chrono_tz::GapInfo::new(&midnight, &zone)?.end)
            .map(|time| time.fixed_offset())
            .ok_or_else(|| CautError::Config(format!("Cannot resolve {date} in {zone}"))),
        BudgetTimezone::Local => Local.from_local_datetime(&midnight)
            .single()
            .map(|time| time.fixed_offset())
            .ok_or_else(|| CautError::Config(format!(
                "Budget midnight on {date} is ambiguous or unavailable locally; set settings.timezone = \"utc\" for explicit UTC periods"
            ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BudgetHealth {
    Ok,
    Warning,
    Exceeded,
    Unknown,
    Unconfigured,
}

impl BudgetHealth {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Exceeded => "exceeded",
            Self::Unknown => "unknown",
            Self::Unconfigured => "unconfigured",
        }
    }
}

/// One configured dollar limit, with complete totals distinguished from lower bounds.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostBudgetStatus {
    #[serde(flatten)]
    pub window: BudgetPeriod,
    pub limit_usd: f64,
    pub limit_source: BudgetPriority,
    pub known_cost_usd: f64,
    pub spent_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub percent_used: Option<f64>,
    pub known_percent_used: Option<f64>,
    pub health: BudgetHealth,
    pub coverage_complete: bool,
    pub priced_responses: usize,
    pub unpriced_responses: usize,
    pub unpriced_models: Vec<String>,
    pub reached_threshold_percent: Option<u8>,
    pub next_alert_percent: Option<u8>,
    pub next_alert_cost_usd: Option<f64>,
    pub remaining_to_next_alert_usd: Option<f64>,
    pub forecast: Option<CostBudgetForecast>,
}

/// A conditional extrapolation of measured spending, not a statistical trend.
///
/// The denominator is the actual elapsed calendar period, including idle time.
/// No projection is available without complete pricing and source coverage or
/// at least one hour between the first and last priced responses in the period.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostBudgetForecast {
    pub method: &'static str,
    pub first_response_at: DateTime<Utc>,
    pub last_response_at: DateTime<Utc>,
    pub elapsed_seconds: f64,
    pub remaining_seconds: f64,
    pub average_usd_per_hour: f64,
    pub projected_period_cost_usd: f64,
    pub projected_over_limit_usd: f64,
    /// A future crossing within this period; absent if the limit is already
    /// reached or the average does not reach it before the exclusive reset.
    pub seconds_until_limit: Option<f64>,
    pub estimated_limit_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderBudgetStatus {
    pub provider: String,
    pub health: BudgetHealth,
    pub source: &'static str,
    pub observed_through_exclusive: DateTime<Utc>,
    pub log_files: usize,
    pub undated_responses: usize,
    pub budgets: Vec<CostBudgetStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quota_budgets: Vec<QuotaBudgetStatus>,
    pub unsupported_limits: Vec<String>,
    pub issues: Vec<String>,
}

/// Combined local spending for every configured member, independent of filters.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateBudgetStatus {
    pub providers: Vec<String>,
    pub health: BudgetHealth,
    pub source: &'static str,
    pub observed_through_exclusive: DateTime<Utc>,
    pub log_files: usize,
    pub undated_responses: usize,
    pub budgets: Vec<CostBudgetStatus>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetReport {
    pub schema_version: &'static str,
    pub command: &'static str,
    pub generated_at: DateTime<Utc>,
    pub config_path: String,
    pub configuration_present: bool,
    pub settings: BudgetSettings,
    pub health: BudgetHealth,
    pub providers: Vec<ProviderBudgetStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<AggregateBudgetStatus>,
    pub note: &'static str,
}

impl BudgetReport {
    /// Automation succeeds with at least one budget and complete, current evidence
    /// below every applicable limit and warning threshold.
    #[must_use]
    pub fn check_passes(&self) -> bool {
        let mut has_budget = false;
        if let Some(aggregate) = &self.aggregate {
            for budget in &aggregate.budgets {
                has_budget = true;
                if budget.health != BudgetHealth::Ok || !budget.coverage_complete {
                    return false;
                }
            }
        }
        for provider in &self.providers {
            if !provider.unsupported_limits.is_empty() {
                return false;
            }
            for quota in &provider.quota_budgets {
                has_budget = true;
                if quota.health != BudgetHealth::Ok {
                    return false;
                }
            }
            for budget in &provider.budgets {
                has_budget = true;
                if budget.health != BudgetHealth::Ok || !budget.coverage_complete {
                    return false;
                }
            }
        }
        has_budget
    }
}

/// Evaluate configured limits using all local response logs, with no rolling
/// 30-day truncation or provider-quota conversion. A missing configuration
/// returns an unconfigured report without creating files.
///
/// # Errors
/// Returns an error for invalid configuration or calendar boundaries.
pub fn build_budget_report(
    config_path: &Path,
    selected: Option<&[Provider]>,
    now: DateTime<Utc>,
) -> Result<BudgetReport> {
    let source = match fs::read_to_string(config_path) {
        Ok(source) => Some(source),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(CautError::Config(format!(
                "Cannot read budget configuration {}: {error}",
                config_path.display()
            )));
        }
    };
    let configuration = source
        .as_deref()
        .map(BudgetConfiguration::parse)
        .transpose()?
        .unwrap_or_default();
    evaluate_budget_configuration(config_path, &configuration, source.is_some(), selected, now)
}

/// Evaluate one validated configuration snapshot. Live monitors retain this
/// snapshot while scanning so a concurrent file edit cannot change its limits.
pub(crate) fn evaluate_budget_configuration(
    config_path: &Path,
    configuration: &BudgetConfiguration,
    configuration_present: bool,
    selected: Option<&[Provider]>,
    now: DateTime<Utc>,
) -> Result<BudgetReport> {
    let providers = selected.map_or_else(
        || {
            let mut providers = Provider::PRIMARY.to_vec();
            for provider in Provider::ALL {
                if configuration
                    .budgets
                    .providers
                    .contains_key(provider.cli_name())
                    && !providers.contains(provider)
                {
                    providers.push(*provider);
                }
            }
            providers
        },
        <[Provider]>::to_vec,
    );
    let configs = configuration.budgets.to_configs();
    let mut seen = HashSet::new();
    let budgets: Vec<_> = providers
        .into_iter()
        .filter(|provider| seen.insert(*provider))
        .map(|provider| resolve_budget(provider, &configs))
        .collect();
    let pricing = if configuration.aggregate.is_some()
        || budgets.iter().any(|budget| has_cost_limits(&budget.limits))
    {
        PricingTable::configured()?
    } else {
        PricingTable::current()
    };
    let observations = collect_budget_observations(&budgets, configuration.aggregate.as_ref());
    let history_path = crate::storage::AppPaths::new().history_db_file();
    let empty = CostObservations::default();
    let mut reports = Vec::new();
    for budget in budgets {
        let mut report = evaluate_provider(
            &budget,
            &configuration.settings,
            observations.get(&budget.provider).unwrap_or(&empty),
            &pricing,
            now,
        )?;
        quota::apply(&mut report, &budget, &history_path, now);
        reports.push(report);
    }
    let aggregate = configuration
        .aggregate
        .as_ref()
        .map(|aggregate| {
            evaluate_aggregate(
                aggregate,
                &configuration.settings,
                &observations,
                &pricing,
                now,
            )
        })
        .transpose()?;
    let health = combine_health(
        reports
            .iter()
            .map(|provider| provider.health)
            .chain(aggregate.iter().map(|status| status.health)),
    );
    Ok(BudgetReport {
        schema_version: "caut.v1",
        command: "budget",
        generated_at: now,
        config_path: config_path.display().to_string(),
        configuration_present,
        settings: configuration.settings.clone(),
        health,
        providers: reports,
        aggregate,
        note: BUDGET_NOTE,
    })
}

const fn has_cost_limits(limits: &BudgetLimits) -> bool {
    limits.daily_cost_usd.is_some()
        || limits.weekly_cost_usd.is_some()
        || limits.monthly_cost_usd.is_some()
}

fn collect_budget_observations(
    budgets: &[ResolvedBudget],
    aggregate: Option<&AggregateBudgetConfiguration>,
) -> HashMap<Provider, CostObservations> {
    // Each provider is read once using the report's pricing snapshot and clock.
    // Aggregate membership never changes with a CLI or API provider filter.
    let mut observations = HashMap::new();
    for budget in budgets {
        if has_cost_limits(&budget.limits) {
            observations
                .entry(budget.provider)
                .or_insert_with(|| read_provider_observations(budget.provider));
        }
    }
    if let Some(aggregate) = aggregate {
        for &provider in &aggregate.providers {
            observations
                .entry(provider)
                .or_insert_with(|| read_provider_observations(provider));
        }
    }
    observations
}

fn read_provider_observations(provider: Provider) -> CostObservations {
    let roots = match provider {
        Provider::Claude => claude_config_dirs().map(|roots| {
            roots
                .into_iter()
                .map(|root| root.join("projects"))
                .collect::<Vec<_>>()
        }),
        Provider::Codex => codex_config_dir()
            .map(|root| vec![root.join("sessions"), root.join("archived_sessions")]),
        Provider::Gemini => gemini_config_dir().map(|root| vec![root.join("tmp")]),
        _ => {
            return CostObservations {
                issues: vec![format!(
                    "{} has no supported local cost source; budget consumption is unknown",
                    provider.cli_name()
                )],
                ..CostObservations::default()
            };
        }
    };
    match roots {
        Ok(roots) => {
            let mut observed = scan_directories_retained(
                provider,
                &roots,
                &crate::storage::AppPaths::new().history_db_file(),
            );
            if observed.log_files == 0 {
                observed
                    .issues
                    .push("No local session logs found; spending is unknown".into());
            }
            observed
        }
        Err(error) => CostObservations {
            issues: vec![error.to_string()],
            ..CostObservations::default()
        },
    }
}

fn evaluate_aggregate(
    config: &AggregateBudgetConfiguration,
    settings: &BudgetSettings,
    observations: &HashMap<Provider, CostObservations>,
    pricing: &PricingTable,
    now: DateTime<Utc>,
) -> Result<AggregateBudgetStatus> {
    let mut issues = Vec::new();
    let mut log_files = 0_usize;
    let mut undated_responses = 0_usize;
    let mut source_complete = true;
    for provider in &config.providers {
        let name = provider.cli_name();
        let Some(observed) = observations.get(provider) else {
            issues.push(format!("{name}: no local cost observation is available"));
            source_complete = false;
            continue;
        };
        log_files = log_files.saturating_add(observed.log_files);
        let undated = observed
            .responses
            .iter()
            .filter(|response| response.timestamp.is_none())
            .count();
        undated_responses = undated_responses.saturating_add(undated);
        source_complete &= observed.log_files > 0 && observed.issues.is_empty() && undated == 0;
        issues.extend(
            observed
                .issues
                .iter()
                .map(|issue| format!("{name}: {issue}")),
        );
        if observed.log_files == 0 && observed.issues.is_empty() {
            issues.push(format!(
                "{name}: no local session logs found; spending is unknown"
            ));
        }
        if undated > 0 {
            issues.push(format!(
                "{name}: {undated} responses have no billing timestamp and cannot be assigned to a period"
            ));
        }
    }
    let mut budgets = Vec::new();
    for period in CostPeriod::ALL {
        let limit = match period {
            CostPeriod::Daily => config.limits.daily_cost_usd,
            CostPeriod::Weekly => config.limits.weekly_cost_usd,
            CostPeriod::Monthly => config.limits.monthly_cost_usd,
        };
        if let Some(limit) = limit {
            let responses = config
                .providers
                .iter()
                .filter_map(|provider| observations.get(provider).map(|value| (*provider, value)))
                .flat_map(|(provider, observed)| {
                    observed
                        .responses
                        .iter()
                        .map(move |response| (Some(provider), response))
                });
            budgets.push(evaluate_window(
                BudgetPeriod::current(period, settings, now)?,
                limit,
                BudgetPriority::Global,
                &config.limits.alert_at_percent,
                responses,
                pricing,
                source_complete,
                now,
            ));
        }
    }
    Ok(AggregateBudgetStatus {
        providers: config
            .providers
            .iter()
            .map(|provider| provider.cli_name().to_string())
            .collect(),
        health: combine_health(budgets.iter().map(|budget| budget.health)),
        source: "localResponseLogs",
        observed_through_exclusive: now,
        log_files,
        undated_responses,
        budgets,
        issues,
    })
}

fn evaluate_provider(
    budget: &ResolvedBudget,
    settings: &BudgetSettings,
    observations: &CostObservations,
    pricing: &PricingTable,
    now: DateTime<Utc>,
) -> Result<ProviderBudgetStatus> {
    let mut unsupported_limits = Vec::new();
    if budget.limits.daily_credits.is_some() {
        unsupported_limits.push("daily_credits".to_string());
    }
    let undated_responses = observations
        .responses
        .iter()
        .filter(|response| response.timestamp.is_none())
        .count();
    let source_complete =
        observations.issues.is_empty() && observations.log_files > 0 && undated_responses == 0;
    let mut issues = observations.issues.clone();
    if undated_responses > 0 {
        issues.push(format!(
            "{undated_responses} responses have no billing timestamp and cannot be assigned to a period"
        ));
    }
    if !unsupported_limits.is_empty() {
        issues.push("Daily credit spending requires a provider-reported credit ledger.".into());
    }
    let mut budgets = Vec::new();
    for period in CostPeriod::ALL {
        let (limit, source) = match period {
            CostPeriod::Daily => (budget.limits.daily_cost_usd, budget.sources.daily_cost_usd),
            CostPeriod::Weekly => (
                budget.limits.weekly_cost_usd,
                budget.sources.weekly_cost_usd,
            ),
            CostPeriod::Monthly => (
                budget.limits.monthly_cost_usd,
                budget.sources.monthly_cost_usd,
            ),
        };
        if let Some(limit) = limit {
            let window = BudgetPeriod::current(period, settings, now)?;
            budgets.push(evaluate_window(
                window,
                limit,
                source.unwrap_or(BudgetPriority::Global),
                &budget.limits.alert_at_percent,
                observations
                    .responses
                    .iter()
                    .map(|response| (None, response)),
                pricing,
                source_complete,
                now,
            ));
        }
    }
    let health = combine_health(
        budgets
            .iter()
            .map(|status| status.health)
            .chain((!unsupported_limits.is_empty()).then_some(BudgetHealth::Unknown)),
    );
    Ok(ProviderBudgetStatus {
        provider: budget.provider.cli_name().to_string(),
        health,
        source: "localResponseLogs",
        observed_through_exclusive: now,
        log_files: observations.log_files,
        undated_responses,
        budgets,
        quota_budgets: Vec::new(),
        unsupported_limits,
        issues,
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_window<'a>(
    window: BudgetPeriod,
    limit: f64,
    source: BudgetPriority,
    thresholds: &[u8],
    responses: impl IntoIterator<Item = (Option<Provider>, &'a SessionResponse)>,
    pricing: &PricingTable,
    source_complete: bool,
    now: DateTime<Utc>,
) -> CostBudgetStatus {
    let start = window.start_inclusive.with_timezone(&Utc);
    let mut known = 0.0;
    let mut priced = 0;
    let mut unpriced = 0;
    let mut models = BTreeSet::new();
    let mut observed_span = None;
    for (provider, response) in responses {
        let Some(timestamp) = response.timestamp else {
            continue;
        };
        if timestamp < start || timestamp >= now {
            continue;
        }
        match pricing.response_cost_at(&response.model, &response.tokens, Some(timestamp)) {
            Some(cost) if cost.is_finite() && cost >= 0.0 => {
                known += cost;
                priced += 1;
                let span = observed_span.get_or_insert((timestamp, timestamp));
                span.0 = span.0.min(timestamp);
                span.1 = span.1.max(timestamp);
            }
            _ => {
                unpriced += 1;
                models.insert(provider.map_or_else(
                    || response.model.clone(),
                    |provider| format!("{}:{}", provider.cli_name(), response.model),
                ));
            }
        }
    }
    let finite_total = known.is_finite();
    let complete = source_complete && unpriced == 0 && finite_total;
    // An overflow cannot serialize as a valid amount or establish a healthy budget.
    if !finite_total {
        known = f64::MAX;
    }
    let known_percent = if limit > 0.0 {
        let percent = (known / limit) * 100.0;
        percent.is_finite().then_some(percent)
    } else {
        None
    };
    let reached = thresholds
        .iter()
        .copied()
        .filter(|percent| known >= limit * (f64::from(*percent) / 100.0))
        .max()
        .filter(|_| limit > 0.0);
    let health = if (limit > 0.0 && known >= limit) || (limit == 0.0 && known > 0.0) {
        BudgetHealth::Exceeded
    } else if reached.is_some() {
        BudgetHealth::Warning
    } else if !complete {
        BudgetHealth::Unknown
    } else {
        BudgetHealth::Ok
    };
    let next_alert_percent = thresholds
        .iter()
        .copied()
        .chain(std::iter::once(100))
        .filter(|percent| limit > 0.0 && known < limit * (f64::from(*percent) / 100.0))
        .min();
    let next_alert_cost = next_alert_percent.map(|percent| limit * (f64::from(percent) / 100.0));
    CostBudgetStatus {
        forecast: complete
            .then(|| period_average_forecast(&window, known, limit, observed_span, now))
            .flatten(),
        window,
        limit_usd: limit,
        limit_source: source,
        known_cost_usd: known,
        spent_usd: complete.then_some(known),
        remaining_usd: complete.then_some((limit - known).max(0.0)),
        percent_used: complete.then_some(known_percent).flatten(),
        known_percent_used: known_percent,
        health,
        coverage_complete: complete,
        priced_responses: priced,
        unpriced_responses: unpriced,
        unpriced_models: models.into_iter().collect(),
        reached_threshold_percent: reached,
        next_alert_percent,
        next_alert_cost_usd: next_alert_cost,
        remaining_to_next_alert_usd: complete
            .then_some(next_alert_cost)
            .flatten()
            .map(|amount| (amount - known).max(0.0)),
    }
}

fn period_average_forecast(
    window: &BudgetPeriod,
    spent: f64,
    limit: f64,
    observed_span: Option<(DateTime<Utc>, DateTime<Utc>)>,
    now: DateTime<Utc>,
) -> Option<CostBudgetForecast> {
    let (first_response_at, last_response_at) = observed_span?;
    if last_response_at - first_response_at < Duration::hours(1) {
        return None;
    }
    let elapsed_seconds = (now - window.start_inclusive.with_timezone(&Utc))
        .to_std()
        .ok()?
        .as_secs_f64();
    let remaining_seconds = (window.resets_at.with_timezone(&Utc) - now)
        .to_std()
        .ok()?
        .as_secs_f64();
    if elapsed_seconds < 3600.0 || remaining_seconds <= 0.0 {
        return None;
    }
    // Calculate with actual durations, not nominal 24-hour days or 30-day
    // months. A local day may span 23 or 25 hours across an offset transition.
    let average_usd_per_hour = spent * (3600.0 / elapsed_seconds);
    let projected_period_cost_usd = spent * (1.0 + remaining_seconds / elapsed_seconds);
    if !average_usd_per_hour.is_finite() || !projected_period_cost_usd.is_finite() {
        return None;
    }
    let crossing = if spent > 0.0 && spent < limit && projected_period_cost_usd > limit {
        let seconds = elapsed_seconds * ((limit - spent) / spent);
        std::time::Duration::try_from_secs_f64(seconds)
            .ok()
            .filter(|duration| !duration.is_zero())
            .and_then(|duration| Duration::from_std(duration).ok())
            .and_then(|duration| now.checked_add_signed(duration))
            .filter(|at| *at < window.resets_at.with_timezone(&Utc))
            .map(|at| (seconds, at))
    } else {
        None
    };
    Some(CostBudgetForecast {
        method: "periodAverage",
        first_response_at,
        last_response_at,
        elapsed_seconds,
        remaining_seconds,
        average_usd_per_hour,
        projected_period_cost_usd,
        projected_over_limit_usd: (projected_period_cost_usd - limit).max(0.0),
        seconds_until_limit: crossing.map(|(seconds, _)| seconds),
        estimated_limit_at: crossing.map(|(_, at)| at),
    })
}

fn combine_health(values: impl IntoIterator<Item = BudgetHealth>) -> BudgetHealth {
    values
        .into_iter()
        .max_by_key(|health| match health {
            BudgetHealth::Unconfigured => 0,
            BudgetHealth::Ok => 1,
            BudgetHealth::Unknown => 2,
            BudgetHealth::Warning => 3,
            BudgetHealth::Exceeded => 4,
        })
        .unwrap_or(BudgetHealth::Unconfigured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pricing::ResponseTokens;
    use crate::core::session_logs::{ResponseProject, SessionResponse};

    fn timestamp(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn settings() -> BudgetSettings {
        BudgetSettings {
            timezone: BudgetTimezone::Utc,
            week_starts_on: WeekStart::Monday,
        }
    }

    fn resolved(source: &str) -> ResolvedBudget {
        let config = BudgetConfiguration::parse(source).unwrap();
        resolve_budget(Provider::Claude, &config.budgets.to_configs())
    }

    fn response(date: Option<&str>, model: &str, output: i64) -> SessionResponse {
        SessionResponse {
            timestamp: date.map(timestamp),
            model: model.into(),
            tokens: ResponseTokens {
                output,
                ..ResponseTokens::default()
            },
            project: ResponseProject::default(),
            dedup_key: None,
            dedup_aliases: Vec::new(),
        }
    }

    fn report(provider: ProviderBudgetStatus) -> BudgetReport {
        BudgetReport {
            schema_version: "caut.v1",
            command: "budget",
            generated_at: timestamp("2026-01-31T12:00:00Z"),
            config_path: "budgets.toml".into(),
            configuration_present: true,
            settings: settings(),
            health: provider.health,
            providers: vec![provider],
            aggregate: None,
            note: BUDGET_NOTE,
        }
    }

    #[test]
    fn aggregate_configuration_is_explicit_and_does_not_change_inheritance() {
        let configuration = BudgetConfiguration::parse(
            "[global]\nmonthly_cost_usd=100\n[aggregate]\nproviders=['codex','claude']\nmonthly_cost_usd=150\nalert_at_percent=[50,90]",
        )
        .unwrap();
        let aggregate = configuration.aggregate.as_ref().unwrap();
        assert_eq!(aggregate.providers, vec![Provider::Claude, Provider::Codex]);
        assert_eq!(aggregate.limits.monthly_cost_usd, Some(150.0));
        for provider in [Provider::Claude, Provider::Codex] {
            let budget = resolve_budget(provider, &configuration.budgets.to_configs());
            assert_eq!(budget.limits.monthly_cost_usd, Some(100.0));
        }
        for source in [
            "[aggregate]\nmonthly_cost_usd=10",
            "[aggregate]\nproviders=[]\nmonthly_cost_usd=10",
            "[aggregate]\nproviders=['claude','claude']\nmonthly_cost_usd=10",
            "[aggregate]\nproviders=['missing']\nmonthly_cost_usd=10",
            "[aggregate]\nproviders=['claude']\ndaily_usage_percent=80",
            "[aggregate]\nproviders=['claude']\nmonthly_cost_usd=10\ndaily_credits=5",
            "[aggregate]\nproviders=['claude']\nmonthly_cost_usd=-1",
            "[aggregate]\nproviders=['claude']\nmonthly_cost_usd=10\nalert_at_percent=[101]",
        ] {
            assert!(BudgetConfiguration::parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn aggregate_costs_share_calendar_boundaries_and_preserve_partial_lower_bounds() {
        let now = timestamp("2026-01-31T12:00:00Z");
        let configuration = BudgetConfiguration::parse(
            "[aggregate]\nproviders=['claude','codex']\ndaily_cost_usd=0.02\nmonthly_cost_usd=0.1\nalert_at_percent=[50]",
        )
        .unwrap();
        let mut observations = HashMap::from([
            (
                Provider::Claude,
                CostObservations {
                    log_files: 1,
                    responses: vec![
                        response(Some("2026-01-31T01:00:00Z"), "claude-sonnet-4-5", 1_000),
                        response(Some("2026-01-30T01:00:00Z"), "claude-sonnet-4-5", 1_000),
                    ],
                    ..CostObservations::default()
                },
            ),
            (
                Provider::Codex,
                CostObservations {
                    log_files: 1,
                    responses: vec![response(Some("2026-01-31T02:00:00Z"), "gpt-4o", 1_000)],
                    ..CostObservations::default()
                },
            ),
        ]);
        let config = configuration.aggregate.as_ref().unwrap();
        let evaluate = |observations: &HashMap<Provider, CostObservations>| {
            evaluate_aggregate(
                config,
                &settings(),
                observations,
                &PricingTable::current(),
                now,
            )
            .unwrap()
        };
        let complete = evaluate(&observations);
        assert_eq!(complete.health, BudgetHealth::Exceeded);
        assert_eq!(complete.log_files, 2);
        assert!((complete.budgets[0].spent_usd.unwrap() - 0.025).abs() < 1e-9);
        assert!((complete.budgets[1].spent_usd.unwrap() - 0.04).abs() < 1e-9);
        assert_eq!(complete.budgets[0].priced_responses, 2);
        assert_eq!(complete.budgets[1].priced_responses, 3);
        assert!(
            complete
                .budgets
                .iter()
                .all(|budget| budget.coverage_complete)
        );
        let daily_forecast = complete.budgets[0].forecast.as_ref().unwrap();
        assert!((daily_forecast.projected_period_cost_usd - 0.05).abs() < 1e-12);
        assert!(daily_forecast.estimated_limit_at.is_none());

        for provider in [Provider::Claude, Provider::Codex] {
            observations
                .get_mut(&provider)
                .unwrap()
                .responses
                .push(response(
                    Some("2026-01-31T03:00:00Z"),
                    "unknown-model",
                    1_000,
                ));
        }
        let partial = evaluate(&observations);
        assert_eq!(partial.budgets[0].health, BudgetHealth::Exceeded);
        assert_eq!(partial.budgets[1].health, BudgetHealth::Unknown);
        assert!(
            partial
                .budgets
                .iter()
                .all(|budget| budget.spent_usd.is_none())
        );
        assert!(
            partial
                .budgets
                .iter()
                .all(|budget| budget.forecast.is_none())
        );
        assert_eq!(
            partial.budgets[0].unpriced_models,
            vec!["claude:unknown-model", "codex:unknown-model"]
        );
        assert!((partial.budgets[0].known_cost_usd - 0.025).abs() < 1e-9);

        observations.remove(&Provider::Codex);
        let missing = evaluate(&observations);
        assert!(!missing.budgets[0].coverage_complete);
        assert!(missing.issues.iter().any(|issue| issue.contains("codex")));
        observations
            .get_mut(&Provider::Claude)
            .unwrap()
            .responses
            .clear();
        observations.insert(Provider::Codex, CostObservations::default());
        let missing_zero = evaluate(&observations);
        assert_eq!(missing_zero.budgets[0].known_cost_usd, 0.0);
        assert_eq!(missing_zero.budgets[0].health, BudgetHealth::Unknown);
        assert!(missing_zero.budgets[0].spent_usd.is_none());
    }

    #[test]
    fn configuration_validates_names_numbers_and_resolves_each_priority() {
        let parsed = BudgetConfiguration::parse(
            r#"
[settings]
timezone = "utc"
week_starts_on = "sunday"
[global]
daily_cost_usd = 10.0
weekly_cost_usd = 50.0
monthly_cost_usd = 150.0
alert_at_percent = [50, 90]
[providers.claude]
daily_cost_usd = 5.0
alert_at_percent = [75]
[providers.claude.override]
monthly_cost_usd = 40.0
"#,
        )
        .unwrap();
        let budget = resolve_budget(Provider::Claude, &parsed.budgets.to_configs());
        assert_eq!(budget.limits.daily_cost_usd, Some(5.0));
        assert_eq!(
            budget.sources.daily_cost_usd,
            Some(BudgetPriority::ProviderSpecific)
        );
        assert_eq!(budget.limits.weekly_cost_usd, Some(50.0));
        assert_eq!(budget.sources.weekly_cost_usd, Some(BudgetPriority::Global));
        assert_eq!(budget.limits.monthly_cost_usd, Some(40.0));
        assert_eq!(
            budget.sources.monthly_cost_usd,
            Some(BudgetPriority::Override)
        );
        assert_eq!(budget.limits.alert_at_percent, vec![50, 75, 90]);
        for invalid in [
            "[cluade]\ndaily_cost_usd = 1",
            "[claude]\ndaliy_cost_usd = 1",
            "[claude]\ndaily_cost_usd = -1",
            "[claude]\ndaily_cost_usd = nan",
            "[claude]\ndaily_cost_usd = inf",
            "[claude]\ndaily_usage_percent = 101",
            "[claude]\nalert_at_percent = [0, 90]",
            "[settings]\ntimezone = 'Mars/Olympus_Mons'",
            "[settings]\nweek_starts_on = 'friday'",
            "[claude]\ndaily_cost_usd = 1\n[providers.Claude]\nweekly_cost_usd = 2",
        ] {
            assert!(BudgetConfiguration::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn named_zone_budgets_follow_local_dates_and_offset_transitions() {
        let config = BudgetConfiguration::parse(
            "[settings]\ntimezone = 'America/New_York'\nweek_starts_on = 'sunday'",
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&config.settings).unwrap()["timezone"],
            "America/New_York"
        );
        for (kind, at, start, reset) in [
            (
                CostPeriod::Daily,
                "2025-03-10T03:30:00Z",
                "2025-03-09T00:00:00-05:00",
                "2025-03-10T00:00:00-04:00",
            ),
            (
                CostPeriod::Daily,
                "2025-11-02T06:30:00Z",
                "2025-11-02T00:00:00-04:00",
                "2025-11-03T00:00:00-05:00",
            ),
            (
                CostPeriod::Weekly,
                "2025-03-10T03:30:00Z",
                "2025-03-09T00:00:00-05:00",
                "2025-03-16T00:00:00-04:00",
            ),
            (
                CostPeriod::Monthly,
                "2025-04-01T02:00:00Z",
                "2025-03-01T00:00:00-05:00",
                "2025-04-01T00:00:00-04:00",
            ),
        ] {
            let window = BudgetPeriod::current(kind, &config.settings, timestamp(at)).unwrap();
            assert_eq!(window.start_inclusive.to_rfc3339(), start);
            assert_eq!(window.resets_at.to_rfc3339(), reset);
        }
    }

    #[test]
    fn midnight_transition_keeps_consecutive_budget_days_contiguous() {
        let config = BudgetConfiguration::parse("[settings]\ntimezone = 'America/Havana'").unwrap();
        for (transition, expected) in [
            ("2025-03-09T05:00:00Z", "2025-03-09T01:00:00-04:00"),
            ("2025-11-02T04:00:00Z", "2025-11-02T00:00:00-04:00"),
        ] {
            let at = timestamp(transition);
            let before = BudgetPeriod::current(
                CostPeriod::Daily,
                &config.settings,
                at - Duration::seconds(1),
            )
            .unwrap();
            let after = BudgetPeriod::current(CostPeriod::Daily, &config.settings, at).unwrap();
            assert_eq!(before.resets_at.to_rfc3339(), expected);
            assert_eq!(after.start_inclusive.to_rfc3339(), expected);
        }
    }

    #[test]
    fn calendar_bounds_cover_full_months_and_year_rollovers() {
        let now = timestamp("2026-12-31T12:00:00Z");
        for (kind, start, reset) in [
            (
                CostPeriod::Daily,
                "2026-12-31T00:00:00Z",
                "2027-01-01T00:00:00Z",
            ),
            (
                CostPeriod::Weekly,
                "2026-12-28T00:00:00Z",
                "2027-01-04T00:00:00Z",
            ),
            (
                CostPeriod::Monthly,
                "2026-12-01T00:00:00Z",
                "2027-01-01T00:00:00Z",
            ),
        ] {
            let period = BudgetPeriod::current(kind, &settings(), now).unwrap();
            assert_eq!(period.start_inclusive.with_timezone(&Utc), timestamp(start));
            assert_eq!(period.resets_at.with_timezone(&Utc), timestamp(reset));
        }
        let sunday = BudgetSettings {
            week_starts_on: WeekStart::Sunday,
            ..settings()
        };
        let week = BudgetPeriod::current(CostPeriod::Weekly, &sunday, now).unwrap();
        assert_eq!(
            week.start_inclusive.with_timezone(&Utc),
            timestamp("2026-12-27T00:00:00Z")
        );
        assert_eq!(
            week.resets_at.with_timezone(&Utc),
            timestamp("2027-01-03T00:00:00Z")
        );
        let february = BudgetPeriod::current(
            CostPeriod::Monthly,
            &settings(),
            timestamp("2028-02-29T23:59:59Z"),
        )
        .unwrap();
        assert_eq!(
            february.resets_at.with_timezone(&Utc),
            timestamp("2028-03-01T00:00:00Z")
        );
    }

    #[test]
    fn event_times_distinguish_day_week_and_full_31_day_month() {
        let budget =
            resolved("[claude]\ndaily_cost_usd=10\nweekly_cost_usd=10\nmonthly_cost_usd=10");
        let observed = CostObservations {
            log_files: 1,
            responses: vec![
                response(Some("2025-12-31T23:59:59Z"), "gpt-4o", 100_000),
                response(Some("2026-01-01T00:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-26T00:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-31T00:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-31T12:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-02-01T00:00:00Z"), "gpt-4o", 100_000),
            ],
            ..CostObservations::default()
        };
        let provider = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-01-31T12:00:00Z"),
        )
        .unwrap();
        for (status, expected) in provider.budgets.iter().zip([1.0, 2.0, 3.0]) {
            assert!((status.spent_usd.unwrap() - expected).abs() < 1e-9);
            assert!(status.coverage_complete);
        }
        assert!(report(provider).check_passes());
    }

    #[test]
    fn cost_forecast_projects_period_average_without_changing_measured_health() {
        let budget = resolved("[claude]\ndaily_cost_usd=3\nalert_at_percent=[90]");
        let observed = CostObservations {
            log_files: 1,
            responses: vec![
                response(Some("2026-01-31T01:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-31T02:00:00Z"), "gpt-4o", 100_000),
            ],
            ..CostObservations::default()
        };
        let provider = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-01-31T12:00:00Z"),
        )
        .unwrap();
        let status = &provider.budgets[0];
        assert_eq!(status.spent_usd, Some(2.0));
        assert_eq!(status.health, BudgetHealth::Ok);
        assert_eq!(status.reached_threshold_percent, None);
        let forecast = status.forecast.as_ref().unwrap();
        assert_eq!(forecast.method, "periodAverage");
        assert_eq!(
            forecast.first_response_at,
            timestamp("2026-01-31T01:00:00Z")
        );
        assert_eq!(forecast.last_response_at, timestamp("2026-01-31T02:00:00Z"));
        assert_eq!(forecast.elapsed_seconds, 43_200.0);
        assert_eq!(forecast.remaining_seconds, 43_200.0);
        assert!((forecast.average_usd_per_hour - 1.0 / 6.0).abs() < 1e-12);
        assert_eq!(forecast.projected_period_cost_usd, 4.0);
        assert_eq!(forecast.projected_over_limit_usd, 1.0);
        assert_eq!(forecast.seconds_until_limit, Some(21_600.0));
        assert_eq!(
            forecast.estimated_limit_at,
            Some(timestamp("2026-01-31T18:00:00Z"))
        );
        assert!(report(provider).check_passes());
    }

    #[test]
    fn cost_forecast_uses_real_dst_and_month_durations() {
        for (period, zone, at, elapsed_hours, total_hours) in [
            (
                CostPeriod::Daily,
                "America/New_York",
                "2026-03-08T17:00:00Z",
                12.0,
                23.0,
            ),
            (
                CostPeriod::Daily,
                "America/New_York",
                "2026-11-01T16:00:00Z",
                12.0,
                25.0,
            ),
            (
                CostPeriod::Weekly,
                "America/New_York",
                "2026-03-05T17:00:00Z",
                84.0,
                167.0,
            ),
            (
                CostPeriod::Monthly,
                "utc",
                "2028-02-15T12:00:00Z",
                348.0,
                696.0,
            ),
        ] {
            let config =
                BudgetConfiguration::parse(&format!("[settings]\ntimezone='{zone}'")).unwrap();
            let now = timestamp(at);
            let window = BudgetPeriod::current(period, &config.settings, now).unwrap();
            let start = window.start_inclusive.with_timezone(&Utc);
            let first = response(Some(&start.to_rfc3339()), "gpt-4o", 100_000);
            let last = response(
                Some(&(start + Duration::hours(1)).to_rfc3339()),
                "gpt-4o",
                100_000,
            );
            let status = evaluate_window(
                window,
                10.0,
                BudgetPriority::Global,
                &[],
                [(None, &first), (None, &last)],
                &PricingTable::current(),
                true,
                now,
            );
            let forecast = status.forecast.as_ref().unwrap();
            assert_eq!(forecast.elapsed_seconds, elapsed_hours * 3600.0, "{at}");
            assert_eq!(
                forecast.remaining_seconds,
                (total_hours - elapsed_hours) * 3600.0,
                "{at}"
            );
            assert!(
                (forecast.projected_period_cost_usd - 2.0 * total_hours / elapsed_hours).abs()
                    < 1e-12,
                "{at}"
            );
            assert!(forecast.estimated_limit_at.is_none());
        }
    }

    #[test]
    fn cost_forecast_requires_a_full_hour_between_in_period_observations() {
        let budget = resolved("[claude]\ndaily_cost_usd=3");
        let now = timestamp("2026-01-31T12:00:00Z");
        let evaluate = |dates: &[&str], now| {
            evaluate_provider(
                &budget,
                &settings(),
                &CostObservations {
                    log_files: 1,
                    responses: dates
                        .iter()
                        .map(|date| response(Some(date), "gpt-4o", 100_000))
                        .collect(),
                    ..CostObservations::default()
                },
                &PricingTable::current(),
                now,
            )
            .unwrap()
        };
        for dates in [
            vec![],
            vec!["2026-01-31T01:00:00Z"],
            vec!["2026-01-31T01:00:00Z", "2026-01-31T01:00:00Z"],
            vec!["2026-01-31T01:00:00Z", "2026-01-31T01:59:59Z"],
            vec!["2026-01-30T01:00:00Z", "2026-01-31T01:00:00Z"],
            vec!["2026-01-31T01:00:00Z", "2026-01-31T12:00:00Z"],
            vec!["2026-01-31T01:00:00Z", "2026-02-01T01:00:00Z"],
        ] {
            assert!(
                evaluate(&dates, now).budgets[0].forecast.is_none(),
                "{dates:?}"
            );
        }
        let dates = ["2026-01-31T00:00:00Z", "2026-01-31T01:00:00Z"];
        let at_last_response = timestamp("2026-01-31T01:00:00Z");
        assert!(
            evaluate(&dates, at_last_response).budgets[0]
                .forecast
                .is_none()
        );
        assert!(
            evaluate(&dates, at_last_response + Duration::milliseconds(1)).budgets[0]
                .forecast
                .is_some()
        );
        assert!(
            evaluate(&dates, timestamp("2026-02-01T00:00:00Z")).budgets[0]
                .forecast
                .is_none()
        );
    }

    #[test]
    fn cost_forecast_suppresses_incomplete_unpriced_and_undated_evidence() {
        let budget = resolved("[claude]\ndaily_cost_usd=3");
        let now = timestamp("2026-01-31T12:00:00Z");
        let complete = CostObservations {
            log_files: 1,
            responses: vec![
                response(Some("2026-01-31T01:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-31T02:00:00Z"), "gpt-4o", 100_000),
            ],
            ..CostObservations::default()
        };
        let evaluate = |observed: &CostObservations| {
            evaluate_provider(
                &budget,
                &settings(),
                observed,
                &PricingTable::current(),
                now,
            )
            .unwrap()
        };
        assert!(evaluate(&complete).budgets[0].forecast.is_some());
        for problem in ["source", "unpriced", "undated", "missing"] {
            let mut observed = CostObservations {
                log_files: complete.log_files,
                responses: complete.responses.clone(),
                ..CostObservations::default()
            };
            match problem {
                "source" => observed.issues.push("A source could not be read".into()),
                "unpriced" => {
                    observed
                        .responses
                        .push(response(Some("2026-01-31T03:00:00Z"), "unknown", 1));
                }
                "undated" => observed.responses.push(response(None, "gpt-4o", 1)),
                "missing" => observed.log_files = 0,
                _ => unreachable!(),
            }
            let report = evaluate(&observed);
            assert!(report.budgets[0].forecast.is_none(), "{problem}");
            assert!(!report.budgets[0].coverage_complete, "{problem}");
            assert_eq!(report.budgets[0].known_cost_usd, 2.0, "{problem}");
        }
    }

    #[test]
    fn cost_forecast_does_not_invent_future_crossings_or_nonfinite_amounts() {
        let now = timestamp("2026-01-31T12:00:00Z");
        let window = BudgetPeriod::current(CostPeriod::Daily, &settings(), now).unwrap();
        let span = Some((
            timestamp("2026-01-31T01:00:00Z"),
            timestamp("2026-01-31T02:00:00Z"),
        ));
        // Zero spending, zero limits, already-reached limits, an exact reset
        // crossing and a comfortably sufficient limit cannot predict a future
        // crossing strictly inside the current period.
        for (spent, limit, projected) in [
            (0.0, 0.0, 0.0),
            (2.0, 0.0, 4.0),
            (2.0, 2.0, 4.0),
            (2.0, 4.0, 4.0),
            (2.0, 5.0, 4.0),
        ] {
            let forecast = period_average_forecast(&window, spent, limit, span, now).unwrap();
            assert_eq!(forecast.projected_period_cost_usd, projected);
            assert!(forecast.estimated_limit_at.is_none());
            assert!(forecast.seconds_until_limit.is_none());
        }
        assert!(period_average_forecast(&window, f64::MAX, f64::MAX, span, now).is_none());
    }

    #[test]
    fn unpriced_responses_cannot_pass_but_known_lower_bounds_can_exceed() {
        let now = timestamp("2026-01-31T12:00:00Z");
        let observed = CostObservations {
            log_files: 1,
            responses: vec![
                response(Some("2026-01-31T01:00:00Z"), "gpt-4o", 100_000),
                response(Some("2026-01-31T02:00:00Z"), "unpriced-model", 100_000),
            ],
            ..CostObservations::default()
        };
        let high_limit = resolved("[claude]\ndaily_cost_usd=10");
        let partial = evaluate_provider(
            &high_limit,
            &settings(),
            &observed,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        let status = &partial.budgets[0];
        assert_eq!(status.health, BudgetHealth::Unknown);
        assert!(status.spent_usd.is_none());
        assert!(status.remaining_usd.is_none());
        assert!(status.percent_used.is_none());
        assert!((status.known_cost_usd - 1.0).abs() < 1e-9);
        assert_eq!(status.unpriced_models, vec!["unpriced-model"]);
        assert!(!report(partial).check_passes());

        let low_limit = resolved("[claude]\ndaily_cost_usd=0.5");
        let exceeded = evaluate_provider(
            &low_limit,
            &settings(),
            &observed,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(exceeded.health, BudgetHealth::Exceeded);
        assert!(exceeded.budgets[0].spent_usd.is_none());
        assert!(!report(exceeded).check_passes());
    }

    #[test]
    fn every_period_reports_its_highest_threshold_and_next_action() {
        let budget = resolved(
            r"
[claude]
daily_cost_usd=1
weekly_cost_usd=1
monthly_cost_usd=1
alert_at_percent=[90,50,75]
",
        );
        let observed = CostObservations {
            log_files: 1,
            responses: vec![response(Some("2026-01-31T01:00:00Z"), "gpt-4o", 80_000)],
            ..CostObservations::default()
        };
        let provider = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-01-31T12:00:00Z"),
        )
        .unwrap();
        assert_eq!(provider.health, BudgetHealth::Warning);
        assert_eq!(provider.budgets.len(), 3);
        for status in &provider.budgets {
            assert_eq!(status.reached_threshold_percent, Some(75));
            assert_eq!(status.next_alert_percent, Some(90));
            assert!((status.remaining_to_next_alert_usd.unwrap() - 0.1).abs() < 1e-9);
        }
        assert!(!report(provider).check_passes());
    }

    #[test]
    fn absent_sources_undated_responses_and_unknown_limit_types_fail_checks() {
        let budget = resolved("[claude]\ndaily_cost_usd=10");
        let now = timestamp("2026-01-31T12:00:00Z");
        let missing = evaluate_provider(
            &budget,
            &settings(),
            &CostObservations::default(),
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(missing.health, BudgetHealth::Unknown);
        assert!(!report(missing).check_passes());
        let no_activity = CostObservations {
            log_files: 1,
            responses: vec![response(Some("2025-12-31T01:00:00Z"), "gpt-4o", 100_000)],
            ..CostObservations::default()
        };
        let zero = evaluate_provider(
            &budget,
            &settings(),
            &no_activity,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(zero.budgets[0].spent_usd, Some(0.0));
        assert!(report(zero).check_passes());
        let undated = CostObservations {
            log_files: 1,
            responses: vec![response(None, "gpt-4o", 100_000)],
            ..CostObservations::default()
        };
        let missing_time = evaluate_provider(
            &budget,
            &settings(),
            &undated,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(missing_time.undated_responses, 1);
        assert!(!report(missing_time).check_passes());
        let unsupported = resolved("[claude]\ndaily_credits=80");
        let usage = evaluate_provider(
            &unsupported,
            &settings(),
            &no_activity,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(usage.health, BudgetHealth::Unknown);
        assert_eq!(usage.unsupported_limits, vec!["daily_credits"]);
        assert!(!report(usage).check_passes());
    }

    #[test]
    fn zero_limit_allows_zero_cost_and_rejects_positive_spending() {
        let budget = resolved("[claude]\ndaily_cost_usd=0");
        let now = timestamp("2026-01-31T12:00:00Z");
        let mut observed = CostObservations {
            log_files: 1,
            ..CostObservations::default()
        };
        let empty = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert!(report(empty).check_passes());
        observed
            .responses
            .push(response(Some("2026-01-31T01:00:00Z"), "gpt-4o", 1));
        let positive = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            now,
        )
        .unwrap();
        assert_eq!(positive.budgets[0].health, BudgetHealth::Exceeded);
        assert!(positive.budgets[0].percent_used.is_none());
    }

    #[test]
    fn archive_copies_are_deduplicated_before_billing_dates_are_filtered() {
        let temp = tempfile::tempdir().unwrap();
        let active = temp.path().join("sessions");
        let archive = temp.path().join("archived_sessions");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&archive).unwrap();
        let fixture = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");
        fs::write(active.join("first.jsonl"), fixture).unwrap();
        fs::write(archive.join("copy.jsonl"), fixture).unwrap();
        let observed = scan_directories(Provider::Codex, &[active, archive]);
        assert_eq!(observed.log_files, 2);
        assert_eq!(observed.responses.len(), 3);
        assert_eq!(observed.issues, Vec::<String>::new());
        let budget = resolve_budget(
            Provider::Codex,
            &BudgetConfiguration::parse("[codex]\ndaily_cost_usd=1\nmonthly_cost_usd=1")
                .unwrap()
                .budgets
                .to_configs(),
        );
        let status = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!((status.budgets[0].spent_usd.unwrap() - 0.002_675).abs() < 1e-9);
        assert!((status.budgets[1].spent_usd.unwrap() - 0.006_925).abs() < 1e-9);
    }

    #[test]
    fn damaged_transcript_keeps_billable_records_on_both_sides_of_an_invalid_line() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");
        let mut bytes = Vec::new();
        for (index, line) in fixture.lines().enumerate() {
            if index == 4 {
                bytes.extend_from_slice(b"\xff\n{broken\n");
            }
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        let path = temp.path().join("damaged.jsonl");
        fs::write(&path, bytes).unwrap();
        let observed = scan_directories(Provider::Codex, &[temp.path().to_path_buf()]);
        assert_eq!(observed.responses.len(), 3);
        assert_eq!(observed.issues.len(), 1);
        assert!(observed.issues[0].contains("2 malformed JSON lines"));

        let budget = resolve_budget(
            Provider::Codex,
            &BudgetConfiguration::parse("[codex]\nmonthly_cost_usd=1")
                .unwrap()
                .budgets
                .to_configs(),
        );
        let status = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!((status.budgets[0].known_cost_usd - 0.006_925).abs() < 1e-9);
        assert!(status.budgets[0].spent_usd.is_none());
        assert!(!report(status).check_passes());
        assert!(
            crate::core::session_logs::CodexSessionParser
                .parse(&path)
                .is_err()
        );
    }

    #[test]
    fn truncated_json_keeps_known_costs_but_never_proves_a_healthy_budget() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");
        fs::write(
            temp.path().join("growing.jsonl"),
            format!("{fixture}{{\"timestamp\":"),
        )
        .unwrap();
        let observed = scan_directories(Provider::Codex, &[temp.path().to_path_buf()]);
        assert_eq!(observed.responses.len(), 3);
        assert!(
            observed
                .issues
                .iter()
                .any(|issue| issue.contains("malformed"))
        );
        let budget = resolve_budget(
            Provider::Codex,
            &BudgetConfiguration::parse("[codex]\nmonthly_cost_usd=1")
                .unwrap()
                .budgets
                .to_configs(),
        );
        let status = evaluate_provider(
            &budget,
            &settings(),
            &observed,
            &PricingTable::current(),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!(status.budgets[0].known_cost_usd > 0.0);
        assert!(status.budgets[0].spent_usd.is_none());
        assert!(!report(status).check_passes());
    }
}
