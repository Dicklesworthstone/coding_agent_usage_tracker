//! Periodic reports from the shared, reconciled native response receipts.
//!
//! Both periods use one scan and one pricing table. Missing evidence stays
//! unknown; unknown tariffs never acquire the session command's fallback price.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use super::models::RobotOutput;
use super::pricing::PricingTable;
use super::provider::{Provider, ProviderSelection};
use super::session_logs::{ResponseProject, SessionLogFinder, SessionResponse, SessionUsage};
use crate::error::{CautError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportPeriod {
    Week,
    Month,
    Custom,
}

/// Calendar choices accepted by every report interface.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CalendarPeriod {
    Week,
    Month,
}

/// A bounded report query. Omission uses defaults; an explicit null is invalid.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReportQuery {
    #[serde(default, deserialize_with = "present_value")]
    pub period: Option<CalendarPeriod>,
    #[serde(default, deserialize_with = "present_value")]
    pub since: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub until: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub provider: Option<String>,
    #[serde(default = "default_report_limit")]
    pub limit: u32,
}

const fn default_report_limit() -> u32 {
    20
}

fn present_value<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl ReportQuery {
    /// Resolve provider defaults and validate the entire query before any scan.
    ///
    /// # Errors
    /// Returns an error for unsupported providers, invalid dates or row limits,
    /// or a mixture of calendar and custom period options.
    pub fn resolve(
        &self,
        default_providers: &[Provider],
        now: DateTime<Utc>,
    ) -> Result<ReportRequest> {
        if self.until.is_some() && self.since.is_none() {
            return Err(CautError::Config(
                "A report end requires a custom start (--since)".into(),
            ));
        }
        if self.period.is_some() && self.since.is_some() {
            return Err(CautError::Config(
                "Choose --period or a custom --since/--until range".into(),
            ));
        }
        let mut providers = self
            .provider
            .as_deref()
            .map(ProviderSelection::from_arg)
            .transpose()?
            .map_or_else(
                || default_providers.to_vec(),
                |selection| selection.providers(),
            );
        providers.retain(|provider| provider.supports_cost_scan());
        providers.sort_unstable_by_key(|provider| provider.cli_name());
        providers.dedup();
        let period = if self.since.is_some() {
            ReportPeriod::Custom
        } else {
            match self.period.unwrap_or(CalendarPeriod::Week) {
                CalendarPeriod::Week => ReportPeriod::Week,
                CalendarPeriod::Month => ReportPeriod::Month,
            }
        };
        let request = ReportRequest {
            period,
            since: self.since.clone(),
            until: self.until.clone(),
            providers,
            limit: self.limit,
        };
        request.validate(now)?;
        Ok(request)
    }
}

/// Explicit half-open bounds. All serialized timestamps are normalized to UTC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeriodBounds {
    pub start_inclusive: DateTime<Utc>,
    pub end_exclusive: DateTime<Utc>,
}

impl PeriodBounds {
    fn contains(&self, at: DateTime<Utc>) -> bool {
        at >= self.start_inclusive && at < self.end_exclusive
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportRequest {
    pub period: ReportPeriod,
    pub since: Option<String>,
    pub until: Option<String>,
    pub providers: Vec<Provider>,
    pub limit: u32,
}

impl ReportRequest {
    /// Validate the request without loading pricing, configuration or sessions.
    ///
    /// # Errors
    /// Returns an error for unsupported providers, row limits or period bounds.
    pub fn validate(&self, now: DateTime<Utc>) -> Result<()> {
        if !(1..=1000).contains(&self.limit) || self.providers.is_empty() {
            return Err(CautError::Config(
                "Reports require native providers and a row limit from 1 to 1000".into(),
            ));
        }
        if self
            .providers
            .iter()
            .any(|provider| !provider.supports_cost_scan())
        {
            return Err(CautError::Config(
                "Reports support Claude, Codex and Gemini native usage".into(),
            ));
        }
        self.bounds(now)?;
        Ok(())
    }

    /// Resolve the current and preceding half-open periods at one captured time.
    ///
    /// # Errors
    /// Returns an error for conflicting, invalid, future or reversed dates.
    pub fn bounds(&self, now: DateTime<Utc>) -> Result<(PeriodBounds, PeriodBounds)> {
        let (start, end, previous_start) = match self.period {
            ReportPeriod::Week => {
                self.validate_calendar_args()?;
                let end = midnight(now.date_naive())?
                    - Duration::days(i64::from(now.weekday().num_days_from_monday()));
                let start = end - Duration::weeks(1);
                (start, end, start - Duration::weeks(1))
            }
            ReportPeriod::Month => {
                self.validate_calendar_args()?;
                let end = month_start(now.date_naive())?;
                let start = previous_month(end)?;
                (start, end, previous_month(start)?)
            }
            ReportPeriod::Custom => {
                let since = self
                    .since
                    .as_deref()
                    .ok_or_else(|| CautError::Config("A custom report requires --since".into()))?;
                let start = boundary(since, false, now)?;
                let end = self
                    .until
                    .as_deref()
                    .map(|value| boundary(value, true, now))
                    .transpose()?
                    .unwrap_or(now);
                if start >= end || end > now {
                    return Err(CautError::Config(
                        "Report start must precede its end; future report bounds are not allowed"
                            .into(),
                    ));
                }
                let previous_start = start.checked_sub_signed(end - start).ok_or_else(|| {
                    CautError::Config("Previous report period is out of range".into())
                })?;
                (start, end, previous_start)
            }
        };
        Ok((
            PeriodBounds {
                start_inclusive: start,
                end_exclusive: end,
            },
            PeriodBounds {
                start_inclusive: previous_start,
                end_exclusive: start,
            },
        ))
    }

    fn validate_calendar_args(&self) -> Result<()> {
        if self.since.is_some() || self.until.is_some() {
            return Err(CautError::Config(
                "Choose --period or a custom --since/--until range".into(),
            ));
        }
        Ok(())
    }
}

fn midnight(date: NaiveDate) -> Result<DateTime<Utc>> {
    date.and_hms_opt(0, 0, 0)
        .map(|at| at.and_utc())
        .ok_or_else(|| CautError::Config("Report date is out of range".into()))
}

fn month_start(date: NaiveDate) -> Result<DateTime<Utc>> {
    date.with_day(1)
        .ok_or_else(|| CautError::Config("Report month is out of range".into()))
        .and_then(midnight)
}

fn previous_month(at: DateTime<Utc>) -> Result<DateTime<Utc>> {
    at.date_naive()
        .pred_opt()
        .ok_or_else(|| CautError::Config("Previous report month is out of range".into()))
        .and_then(month_start)
}

fn boundary(value: &str, end: bool, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        return Ok(at.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        CautError::Config("Report dates must be UTC YYYY-MM-DD or RFC 3339 timestamps".into())
    })?;
    if date > now.date_naive() {
        return Err(CautError::Config(
            "Future report dates are not allowed".into(),
        ));
    }
    if end {
        let next = date
            .succ_opt()
            .ok_or_else(|| CautError::Config("Report end date is out of range".into()))?;
        Ok(midnight(next)?.min(now))
    } else {
        midnight(date)
    }
}

/// Null counts mean a source could not establish even a zero for the period.
/// Non-null counts with incomplete coverage are observed subtotals.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportTotals {
    pub session_count: Option<i64>,
    pub response_count: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub known_cost_usd: Option<f64>,
    pub unpriced_responses: Option<i64>,
    pub unpriced_tokens: Option<i64>,
    pub coverage_complete: bool,
    pub pricing_complete: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderReport {
    pub provider: String,
    pub totals: ReportTotals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReport {
    pub provider: String,
    pub session_id: String,
    pub first_response_at: DateTime<Utc>,
    pub last_response_at: DateTime<Utc>,
    pub totals: ReportTotals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReport {
    pub provider: String,
    pub model: String,
    pub totals: ReportTotals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectReport {
    pub project_path: Option<String>,
    pub attribution: &'static str,
    pub providers: Vec<String>,
    pub totals: ReportTotals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeriodReport {
    pub period: PeriodBounds,
    pub totals: ReportTotals,
    pub providers: Vec<ProviderReport>,
    pub sessions: Vec<SessionReport>,
    pub models: Vec<ModelReport>,
    pub projects: Vec<ProjectReport>,
    pub project_attribution_complete: bool,
    pub omitted_sessions: usize,
    pub omitted_models: usize,
    pub omitted_projects: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndatedUsage {
    pub response_count: i64,
    pub total_tokens: i64,
    pub known_cost_usd: Option<f64>,
    pub unpriced_responses: i64,
    pub unpriced_tokens: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCoverage {
    pub provider: String,
    pub receipts_available: bool,
    pub complete: bool,
    pub undated_usage: Option<UndatedUsage>,
    pub future_responses: i64,
    pub issues: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountChange {
    pub delta: Option<i64>,
    pub percent_change: Option<f64>,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostChange {
    pub delta: Option<f64>,
    pub percent_change: Option<f64>,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Comparison {
    pub total_tokens: CountChange,
    pub responses: CountChange,
    pub sessions: CountChange,
    pub cost_usd: CostChange,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderComparison {
    pub provider: String,
    pub change: Comparison,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeriodicReport {
    pub as_of: DateTime<Utc>,
    pub period_kind: ReportPeriod,
    pub timezone: &'static str,
    pub current: PeriodReport,
    pub previous: PeriodReport,
    pub comparison: Comparison,
    pub provider_comparisons: Vec<ProviderComparison>,
    pub coverage: Vec<ProviderCoverage>,
    pub note: &'static str,
}

#[derive(Default)]
struct Totals {
    sessions: i64,
    responses: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    tokens: i64,
    cost: f64,
    priced: i64,
    unpriced: i64,
    unpriced_tokens: i64,
}

#[derive(Default)]
struct ProjectTotals {
    providers: BTreeSet<String>,
    totals: Totals,
}

fn add(left: &mut i64, right: i64) -> Result<()> {
    *left = left
        .checked_add(right)
        .filter(|value| *value >= 0)
        .ok_or_else(|| {
            CautError::Config("Report token or response count is out of range".into())
        })?;
    Ok(())
}

fn add_cost(left: &mut f64, right: f64) -> Result<()> {
    let sum = *left + right;
    if !sum.is_finite() || sum < 0.0 {
        return Err(CautError::Config(
            "Report cost subtotal is out of range".into(),
        ));
    }
    *left = sum;
    Ok(())
}

impl Totals {
    fn observe(&mut self, response: &SessionResponse, pricing: &PricingTable) -> Result<()> {
        let token = response.tokens;
        let parts = [
            token.input,
            token.output,
            token.cache_read,
            token.cache_write_5m,
            token.cache_write_1h,
        ];
        if parts.iter().any(|value| *value < 0) {
            return Err(CautError::Config(
                "A report receipt contains negative token counts".into(),
            ));
        }
        let mut total = 0;
        for value in parts {
            add(&mut total, value)?;
        }
        add(&mut self.responses, 1)?;
        add(&mut self.input, token.input)?;
        add(&mut self.output, token.output)?;
        add(&mut self.cache_read, token.cache_read)?;
        add(&mut self.cache_write, token.cache_write_5m)?;
        add(&mut self.cache_write, token.cache_write_1h)?;
        add(&mut self.tokens, total)?;
        if let Some(cost) = pricing
            .response_cost_at(&response.model, &token, response.timestamp)
            .filter(|cost| cost.is_finite() && *cost >= 0.0)
        {
            add_cost(&mut self.cost, cost)?;
            add(&mut self.priced, 1)?;
        } else {
            add(&mut self.unpriced, 1)?;
            add(&mut self.unpriced_tokens, total)?;
        }
        Ok(())
    }

    fn merge(&mut self, other: &Self) -> Result<()> {
        add(&mut self.sessions, other.sessions)?;
        add(&mut self.responses, other.responses)?;
        add(&mut self.input, other.input)?;
        add(&mut self.output, other.output)?;
        add(&mut self.cache_read, other.cache_read)?;
        add(&mut self.cache_write, other.cache_write)?;
        add(&mut self.tokens, other.tokens)?;
        add_cost(&mut self.cost, other.cost)?;
        add(&mut self.priced, other.priced)?;
        add(&mut self.unpriced, other.unpriced)?;
        add(&mut self.unpriced_tokens, other.unpriced_tokens)
    }

    fn finish(&self, coverage_complete: bool) -> ReportTotals {
        let observed = self.responses > 0 || coverage_complete;
        ReportTotals {
            session_count: observed.then_some(self.sessions),
            response_count: observed.then_some(self.responses),
            input_tokens: observed.then_some(self.input),
            output_tokens: observed.then_some(self.output),
            cache_read_tokens: observed.then_some(self.cache_read),
            cache_creation_tokens: observed.then_some(self.cache_write),
            total_tokens: observed.then_some(self.tokens),
            known_cost_usd: (self.priced > 0 || self.responses == 0 && coverage_complete)
                .then_some(self.cost),
            unpriced_responses: observed.then_some(self.unpriced),
            unpriced_tokens: observed.then_some(self.unpriced_tokens),
            coverage_complete,
            pricing_complete: observed && self.unpriced == 0,
        }
    }
}

struct Source {
    provider: Provider,
    sessions: Vec<SessionUsage>,
    coverage: ProviderCoverage,
}

impl Source {
    fn new(
        provider: Provider,
        sessions: Vec<SessionUsage>,
        mut issues: Vec<String>,
        pricing: &PricingTable,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let mut undated = Totals::default();
        let mut future_responses = 0;
        let mut receipts_available = false;
        for response in sessions.iter().flat_map(|session| &session.responses) {
            receipts_available = true;
            match response.timestamp {
                None => undated.observe(response, pricing)?,
                Some(at) if at > now => add(&mut future_responses, 1)?,
                Some(_) => {}
            }
        }
        if !receipts_available {
            issues.push(
                "No billable native response receipts were found; usage is unknown, not zero"
                    .into(),
            );
        }
        if undated.responses > 0 {
            issues.push(format!(
                "{} response(s) have no billing timestamp and cannot be assigned to either period",
                undated.responses
            ));
        }
        if future_responses > 0 {
            issues.push(format!("{future_responses} response(s) are dated after the report time and cannot establish historical coverage"));
        }
        issues.sort();
        issues.dedup();
        let coverage = ProviderCoverage {
            provider: provider.cli_name().into(),
            receipts_available,
            complete: issues.is_empty(),
            undated_usage: (undated.responses > 0).then_some(UndatedUsage {
                response_count: undated.responses,
                total_tokens: undated.tokens,
                known_cost_usd: (undated.priced > 0).then_some(undated.cost),
                unpriced_responses: undated.unpriced,
                unpriced_tokens: undated.unpriced_tokens,
            }),
            future_responses,
            issues,
        };
        Ok(Self {
            provider,
            sessions,
            coverage,
        })
    }
}

/// Scan each selected provider once and build adjacent, comparable reports.
///
/// # Errors
/// Returns an error for invalid bounds, provider selection, configuration or
/// arithmetic overflow. Source failures remain visible as incomplete reports.
pub fn build(request: &ReportRequest) -> Result<PeriodicReport> {
    build_at(request, Utc::now())
}

/// Build using the same time captured when the caller admitted the request.
///
/// # Errors
/// Returns the same validation, configuration and arithmetic errors as [`build`].
pub fn build_at(request: &ReportRequest, now: DateTime<Utc>) -> Result<PeriodicReport> {
    request.validate(now)?;
    let (current, previous) = request.bounds(now)?;
    let mut providers = request.providers.clone();
    providers.sort_unstable_by_key(|provider| provider.cli_name());
    providers.dedup();
    let pricing = PricingTable::configured()?;
    let finder = SessionLogFinder::new()?;
    let mut sources = Vec::new();
    for provider in providers {
        let (sessions, issues) = finder.scan_sessions(provider);
        sources.push(Source::new(provider, sessions, issues, &pricing, now)?);
    }
    assemble(
        request.period,
        now,
        current,
        previous,
        sources,
        &pricing,
        request.limit,
    )
}

/// Build the native report envelope shared by the CLI, HTTP and MCP interfaces.
///
/// # Errors
/// Returns the same errors as [`build`]; source issues remain in the envelope.
pub fn build_output(request: &ReportRequest) -> Result<RobotOutput<Vec<PeriodicReport>>> {
    build_output_at(request, Utc::now())
}

/// Build a native envelope whose bounds and `generatedAt` use one captured time.
///
/// # Errors
/// Returns the same errors as [`build_at`].
pub fn build_output_at(
    request: &ReportRequest,
    as_of: DateTime<Utc>,
) -> Result<RobotOutput<Vec<PeriodicReport>>> {
    let report = build_at(request, as_of)?;
    let errors = report
        .coverage
        .iter()
        .flat_map(|source| {
            source
                .issues
                .iter()
                .map(|issue| format!("{}: {issue}", source.provider))
        })
        .collect();
    let mut output = RobotOutput::with_errors("report", vec![report], errors);
    output.generated_at = as_of;
    Ok(output)
}

fn assemble(
    period_kind: ReportPeriod,
    as_of: DateTime<Utc>,
    current: PeriodBounds,
    previous: PeriodBounds,
    sources: Vec<Source>,
    pricing: &PricingTable,
    limit: u32,
) -> Result<PeriodicReport> {
    let current = summarize(&sources, current, pricing, limit)?;
    let previous = summarize(&sources, previous, pricing, limit)?;
    let provider_comparisons = current
        .providers
        .iter()
        .zip(&previous.providers)
        .map(|(left, right)| ProviderComparison {
            provider: left.provider.clone(),
            change: compare(&left.totals, &right.totals),
        })
        .collect();
    Ok(PeriodicReport {
        as_of,
        period_kind,
        timezone: "UTC",
        comparison: compare(&current.totals, &previous.totals),
        current,
        previous,
        provider_comparisons,
        coverage: sources.into_iter().map(|source| source.coverage).collect(),
        note: "API token-price estimates from observed native receipts, not invoices, subscription charges or productivity savings. Missing sources and undated receipts make both periods incomplete. Period totals are not normalized for different calendar-month lengths. Breakdown rows are ranked by known cost, then tokens; totals include omitted rows. A session can appear under several models or projects. Project costs use each response's working-directory evidence; missing and conflicting evidence remain in separate unknown buckets.",
    })
}

fn summarize(
    sources: &[Source],
    period: PeriodBounds,
    pricing: &PricingTable,
    limit: u32,
) -> Result<PeriodReport> {
    let mut total = Totals::default();
    let complete = sources.iter().all(|source| source.coverage.complete);
    let mut output = PeriodReport {
        period,
        totals: total.finish(complete),
        providers: Vec::new(),
        sessions: Vec::new(),
        models: Vec::new(),
        projects: Vec::new(),
        project_attribution_complete: true,
        omitted_sessions: 0,
        omitted_models: 0,
        omitted_projects: 0,
    };
    let mut projects = BTreeMap::<ResponseProject, ProjectTotals>::new();
    for source in sources {
        summarize_provider(source, pricing, &mut output, &mut total, &mut projects)?;
    }
    output.totals = total.finish(complete);
    // Unassigned responses may belong to any named project. Their existence
    // leaves named project totals partial without invalidating provider totals.
    let project_coverage_complete = complete && output.project_attribution_complete;
    output.projects = projects
        .into_iter()
        .map(|(project, usage)| ProjectReport {
            project_path: project.path().map(|path| path.display().to_string()),
            attribution: project.status(),
            providers: usage.providers.into_iter().collect(),
            totals: usage.totals.finish(project_coverage_complete),
        })
        .collect();
    output.sessions.sort_by(|left, right| {
        rank(&left.totals, &right.totals)
            .then_with(|| left.provider.cmp(&right.provider))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    output.models.sort_by(|left, right| {
        rank(&left.totals, &right.totals)
            .then_with(|| left.provider.cmp(&right.provider))
            .then_with(|| left.model.cmp(&right.model))
    });
    output.projects.sort_by(|left, right| {
        rank(&left.totals, &right.totals)
            .then_with(|| left.project_path.cmp(&right.project_path))
            .then_with(|| left.attribution.cmp(right.attribution))
    });
    let limit = usize::try_from(limit)
        .map_err(|_| CautError::Config("Report row limit is out of range".into()))?;
    output.omitted_sessions = output.sessions.len().saturating_sub(limit);
    output.omitted_models = output.models.len().saturating_sub(limit);
    output.omitted_projects = output.projects.len().saturating_sub(limit);
    output.sessions.truncate(limit);
    output.models.truncate(limit);
    output.projects.truncate(limit);
    Ok(output)
}

fn summarize_provider(
    source: &Source,
    pricing: &PricingTable,
    output: &mut PeriodReport,
    total: &mut Totals,
    projects: &mut BTreeMap<ResponseProject, ProjectTotals>,
) -> Result<()> {
    let mut provider_total = Totals::default();
    let mut models = BTreeMap::<String, Totals>::new();
    for session in &source.sessions {
        let mut session_total = Totals::default();
        let mut session_models = BTreeSet::new();
        let mut session_projects = BTreeSet::new();
        let mut first = None;
        let mut last = None;
        for response in &session.responses {
            let Some(at) = response.timestamp.filter(|at| output.period.contains(*at)) else {
                continue;
            };
            first = Some(first.map_or(at, |previous: DateTime<Utc>| previous.min(at)));
            last = Some(last.map_or(at, |previous: DateTime<Utc>| previous.max(at)));
            session_total.observe(response, pricing)?;
            models
                .entry(response.model.clone())
                .or_default()
                .observe(response, pricing)?;
            session_models.insert(&response.model);
            let project = projects.entry(response.project.clone()).or_default();
            project.providers.insert(source.provider.cli_name().into());
            project.totals.observe(response, pricing)?;
            session_projects.insert(&response.project);
            if !matches!(response.project, ResponseProject::Known(_)) {
                output.project_attribution_complete = false;
            }
        }
        if let Some((first_response_at, last_response_at)) = first.zip(last) {
            session_total.sessions = 1;
            provider_total.merge(&session_total)?;
            for model in session_models {
                if let Some(totals) = models.get_mut(model) {
                    add(&mut totals.sessions, 1)?;
                }
            }
            for project in session_projects {
                if let Some(usage) = projects.get_mut(project) {
                    add(&mut usage.totals.sessions, 1)?;
                }
            }
            output.sessions.push(SessionReport {
                provider: source.provider.cli_name().into(),
                session_id: session.session_id.clone(),
                first_response_at,
                last_response_at,
                totals: session_total.finish(source.coverage.complete),
            });
        }
    }
    total.merge(&provider_total)?;
    output.providers.push(ProviderReport {
        provider: source.provider.cli_name().into(),
        totals: provider_total.finish(source.coverage.complete),
    });
    output
        .models
        .extend(models.into_iter().map(|(model, totals)| ModelReport {
            provider: source.provider.cli_name().into(),
            model,
            totals: totals.finish(source.coverage.complete),
        }));
    Ok(())
}

fn rank(left: &ReportTotals, right: &ReportTotals) -> std::cmp::Ordering {
    right
        .known_cost_usd
        .unwrap_or(-1.0)
        .total_cmp(&left.known_cost_usd.unwrap_or(-1.0))
        .then_with(|| right.total_tokens.cmp(&left.total_tokens))
}

fn compare(current: &ReportTotals, previous: &ReportTotals) -> Comparison {
    let complete = current.coverage_complete && previous.coverage_complete;
    let reason = if !complete {
        Some("incompleteCoverage")
    } else if !current.pricing_complete || !previous.pricing_complete {
        Some("unpricedUsage")
    } else {
        None
    };
    let cost_usd = match (reason, current.known_cost_usd, previous.known_cost_usd) {
        (None, Some(current), Some(previous)) => CostChange {
            delta: Some(current - previous),
            percent_change: percent_change(current, previous),
            reason: (previous == 0.0).then_some("previousZero"),
        },
        _ => CostChange {
            delta: None,
            percent_change: None,
            reason: reason.or(Some("incompleteCoverage")),
        },
    };
    Comparison {
        total_tokens: count_change(current.total_tokens, previous.total_tokens, complete),
        responses: count_change(current.response_count, previous.response_count, complete),
        sessions: count_change(current.session_count, previous.session_count, complete),
        cost_usd,
    }
}

#[allow(clippy::cast_precision_loss)] // Exact count deltas remain integers; percentages are estimates.
fn count_change(current: Option<i64>, previous: Option<i64>, complete: bool) -> CountChange {
    match (complete, current, previous) {
        (true, Some(current), Some(previous)) => CountChange {
            delta: Some(current - previous),
            percent_change: percent_change(current as f64, previous as f64),
            reason: (previous == 0).then_some("previousZero"),
        },
        _ => CountChange {
            delta: None,
            percent_change: None,
            reason: Some("incompleteCoverage"),
        },
    }
}

fn percent_change(current: f64, previous: f64) -> Option<f64> {
    (previous > 0.0)
        .then(|| (current / previous - 1.0) * 100.0)
        .filter(|value| value.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pricing::ResponseTokens;

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn request(period: ReportPeriod) -> ReportRequest {
        ReportRequest {
            period,
            since: None,
            until: None,
            providers: vec![Provider::Codex],
            limit: 20,
        }
    }

    fn response(time: Option<&str>, model: &str, input: i64) -> SessionResponse {
        SessionResponse {
            timestamp: time.map(at),
            model: model.into(),
            tokens: ResponseTokens {
                input,
                ..ResponseTokens::default()
            },
            project: ResponseProject::Unknown,
            dedup_key: None,
            dedup_aliases: Vec::new(),
        }
    }

    fn source(provider: Provider, responses: Vec<SessionResponse>, issues: Vec<String>) -> Source {
        Source::new(
            provider,
            vec![SessionUsage {
                session_id: "resumed-session".into(),
                responses,
                ..SessionUsage::default()
            }],
            issues,
            &PricingTable::current(),
            at("2026-12-04T12:00:00Z"),
        )
        .unwrap()
    }

    fn report(sources: Vec<Source>, limit: u32) -> PeriodicReport {
        assemble(
            ReportPeriod::Custom,
            at("2026-12-04T12:00:00Z"),
            PeriodBounds {
                start_inclusive: at("2026-12-02T00:00:00Z"),
                end_exclusive: at("2026-12-03T00:00:00Z"),
            },
            PeriodBounds {
                start_inclusive: at("2026-12-01T00:00:00Z"),
                end_exclusive: at("2026-12-02T00:00:00Z"),
            },
            sources,
            &PricingTable::current(),
            limit,
        )
        .unwrap()
    }

    #[test]
    fn report_query_resolves_local_defaults_and_explicit_provider_choices() {
        let now = at("2026-12-07T00:00:00Z");
        let query: ReportQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        let resolved = query
            .resolve(&[Provider::Cursor, Provider::Claude, Provider::Claude], now)
            .unwrap();
        assert_eq!(resolved.period, ReportPeriod::Week);
        assert_eq!(resolved.providers, [Provider::Claude]);
        assert_eq!(resolved.limit, 20);
        assert_eq!(
            resolved.bounds(now).unwrap().0.end_exclusive,
            at("2026-12-07T00:00:00Z")
        );
        assert_eq!(
            resolved
                .bounds(at("2026-12-06T23:59:59Z"))
                .unwrap()
                .0
                .end_exclusive,
            at("2026-11-30T00:00:00Z")
        );
        let all: ReportQuery =
            serde_json::from_value(serde_json::json!({"provider": "all", "limit": 1000})).unwrap();
        assert_eq!(
            all.resolve(&[Provider::Claude], now).unwrap().providers,
            [Provider::Claude, Provider::Codex, Provider::Gemini]
        );
        assert!(query.resolve(&[], now).is_err());
        assert!(query.resolve(&[Provider::Cursor], now).is_err());
        let mut invalid = request(ReportPeriod::Week);
        invalid.providers = vec![Provider::Cursor];
        assert!(invalid.validate(now).is_err());
    }

    #[test]
    fn report_query_rejects_unknown_fields_nulls_and_wrong_types() {
        for value in [
            serde_json::json!({"period": null}),
            serde_json::json!({"since": null}),
            serde_json::json!({"until": null}),
            serde_json::json!({"provider": null}),
            serde_json::json!({"limit": null}),
            serde_json::json!({"limit": "20"}),
            serde_json::json!({"limit": -1}),
            serde_json::json!({"limit": 1.5}),
            serde_json::json!({"since": false}),
            serde_json::json!({"provider": ["claude"]}),
            serde_json::json!({"period": "custom"}),
            serde_json::json!({"path": "/another/receipt.jsonl"}),
        ] {
            assert!(
                serde_json::from_value::<ReportQuery>(value.clone()).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn report_query_validates_ranges_before_loading_any_evidence() {
        let now = at("2026-12-07T12:00:00Z");
        for value in [
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": 1001}),
            serde_json::json!({"provider": "cursor"}),
            serde_json::json!({"provider": ""}),
            serde_json::json!({"period": "month", "since": "2026-12-01"}),
            serde_json::json!({"until": "2026-12-01"}),
            serde_json::json!({"since": "not-a-date"}),
            serde_json::json!({"since": "2026-12-08"}),
            serde_json::json!({"since": "2026-12-01", "until": "2026-12-08"}),
            serde_json::json!({"since": "2026-12-02", "until": "2026-12-01"}),
        ] {
            let query: ReportQuery = serde_json::from_value(value.clone()).unwrap();
            assert!(query.resolve(Provider::PRIMARY, now).is_err(), "{value}");
        }
        let query: ReportQuery = serde_json::from_value(serde_json::json!({
            "since": "2026-12-07T00:00:00Z", "provider": "gemini", "limit": 1
        }))
        .unwrap();
        let request = query.resolve(Provider::PRIMARY, now).unwrap();
        assert_eq!(request.period, ReportPeriod::Custom);
        assert_eq!(request.providers, [Provider::Gemini]);
        let (current, previous) = request.bounds(now).unwrap();
        assert_eq!(current.end_exclusive, now);
        assert_eq!(previous.end_exclusive, current.start_inclusive);
        assert_eq!(previous.start_inclusive, at("2026-12-06T12:00:00Z"));
    }

    #[test]
    fn completed_calendar_periods_cross_year_and_leap_month_boundaries() {
        let (current, previous) = request(ReportPeriod::Week)
            .bounds(at("2026-01-05T12:30:00Z"))
            .unwrap();
        assert_eq!(current.start_inclusive, at("2025-12-29T00:00:00Z"));
        assert_eq!(current.end_exclusive, at("2026-01-05T00:00:00Z"));
        assert_eq!(previous.start_inclusive, at("2025-12-22T00:00:00Z"));
        assert_eq!(previous.end_exclusive, current.start_inclusive);

        let (current, previous) = request(ReportPeriod::Month)
            .bounds(at("2024-03-15T12:30:00Z"))
            .unwrap();
        assert_eq!(current.start_inclusive, at("2024-02-01T00:00:00Z"));
        assert_eq!(current.end_exclusive, at("2024-03-01T00:00:00Z"));
        assert_eq!(previous.start_inclusive, at("2024-01-01T00:00:00Z"));
        assert_eq!(
            (current.end_exclusive - current.start_inclusive).num_days(),
            29
        );
        assert_eq!(
            (previous.end_exclusive - previous.start_inclusive).num_days(),
            31
        );
    }

    #[test]
    fn custom_bounds_normalize_offsets_and_clip_today_without_overlapping_comparison() {
        let now = at("2026-12-04T12:00:00Z");
        let mut options = request(ReportPeriod::Custom);
        options.since = Some("2026-12-03T19:00:00-05:00".into());
        options.until = Some("2026-12-04".into());
        let (current, previous) = options.bounds(now).unwrap();
        assert_eq!(current.start_inclusive, at("2026-12-04T00:00:00Z"));
        assert_eq!(current.end_exclusive, now);
        assert_eq!(previous.start_inclusive, at("2026-12-03T12:00:00Z"));
        assert_eq!(previous.end_exclusive, current.start_inclusive);
        for invalid in [
            "2026-12-05",
            "2026-12-04T12:00:01Z",
            "not-a-date",
            "2026-12-03",
        ] {
            options.until = Some(invalid.into());
            assert!(options.bounds(now).is_err(), "{invalid}");
        }
    }

    #[test]
    fn unpriced_model_keeps_known_subtotals_but_prevents_dollar_comparison() {
        let output = report(
            vec![source(
                Provider::Codex,
                vec![
                    response(Some("2026-12-01T12:00:00Z"), "gpt-4.1", 1_000_000),
                    response(Some("2026-12-02T00:00:00Z"), "gpt-4.1", 2_000_000),
                    response(Some("2026-12-02T12:00:00Z"), "unknown-model", 1_000),
                    response(Some("2026-12-03T00:00:00Z"), "gpt-4.1", 9_000_000),
                ],
                Vec::new(),
            )],
            1,
        );
        let totals = &output.current.totals;
        assert_eq!(totals.total_tokens, Some(2_001_000));
        assert_eq!(totals.response_count, Some(2));
        assert_eq!(totals.session_count, Some(1));
        assert_eq!(totals.unpriced_tokens, Some(1_000));
        assert!((totals.known_cost_usd.unwrap() - 4.0).abs() < 1e-10);
        assert!(totals.coverage_complete);
        assert!(!totals.pricing_complete);
        assert_eq!(output.comparison.total_tokens.delta, Some(1_001_000));
        assert_eq!(output.comparison.cost_usd.delta, None);
        assert_eq!(output.comparison.cost_usd.reason, Some("unpricedUsage"));
        assert_eq!(output.current.models.len(), 1);
        assert_eq!(output.current.omitted_models, 1);
        assert_eq!(output.current.models[0].model, "gpt-4.1");
        assert_eq!(output.previous.totals.total_tokens, Some(1_000_000));
    }

    #[test]
    fn empty_unreadable_and_undated_sources_do_not_establish_zero_or_reliable_trends() {
        for missing in [
            source(Provider::Codex, Vec::new(), Vec::new()),
            source(
                Provider::Codex,
                Vec::new(),
                vec!["cannot read native directory".into()],
            ),
            source(
                Provider::Codex,
                vec![response(None, "gpt-4.1", 1_000)],
                Vec::new(),
            ),
            source(
                Provider::Codex,
                vec![response(Some("2026-12-05T00:00:00Z"), "gpt-4.1", 1_000)],
                Vec::new(),
            ),
        ] {
            let output = report(vec![missing], 20);
            assert!(!output.coverage[0].complete);
            assert_ne!(output.coverage[0].issues, [] as [String; 0]);
            for period in [&output.current, &output.previous] {
                assert_eq!(period.totals.total_tokens, None);
                assert_eq!(period.totals.known_cost_usd, None);
            }
            assert_eq!(output.comparison.total_tokens.delta, None);
            assert_eq!(output.comparison.cost_usd.delta, None);
        }
    }

    #[test]
    fn a_clean_known_source_can_establish_an_empty_period_but_not_a_percentage_from_zero() {
        let output = report(
            vec![source(
                Provider::Codex,
                vec![response(Some("2026-11-30T12:00:00Z"), "gpt-4.1", 1_000)],
                Vec::new(),
            )],
            20,
        );
        assert_eq!(output.current.totals.total_tokens, Some(0));
        assert_eq!(output.current.totals.known_cost_usd, Some(0.0));
        assert!(output.current.totals.coverage_complete);
        assert_eq!(output.comparison.total_tokens.delta, Some(0));
        assert_eq!(output.comparison.total_tokens.percent_change, None);
        assert_eq!(output.comparison.cost_usd.reason, Some("previousZero"));
    }

    #[test]
    fn healthy_provider_comparisons_survive_unrelated_missing_sources() {
        let output = report(
            vec![
                source(
                    Provider::Codex,
                    vec![
                        response(Some("2026-12-01T12:00:00Z"), "gpt-4.1", 1_000_000),
                        response(Some("2026-12-02T12:00:00Z"), "gpt-4.1", 2_000_000),
                    ],
                    Vec::new(),
                ),
                source(Provider::Claude, Vec::new(), Vec::new()),
            ],
            20,
        );
        assert_eq!(output.current.totals.total_tokens, Some(2_000_000));
        assert!(!output.current.totals.coverage_complete);
        assert_eq!(output.comparison.cost_usd.delta, None);
        assert_eq!(
            output.provider_comparisons[0].change.total_tokens.delta,
            Some(1_000_000)
        );
        assert!(
            (output.provider_comparisons[0]
                .change
                .cost_usd
                .delta
                .unwrap()
                - 2.0)
                .abs()
                < 1e-10
        );
    }

    #[test]
    fn an_unknown_tariff_with_zero_tokens_is_not_a_confirmed_free_response() {
        let output = report(
            vec![source(
                Provider::Codex,
                vec![response(Some("2026-12-02T12:00:00Z"), "unknown-model", 0)],
                Vec::new(),
            )],
            20,
        );
        assert_eq!(output.current.totals.total_tokens, Some(0));
        assert_eq!(output.current.totals.unpriced_responses, Some(1));
        assert_eq!(output.current.totals.known_cost_usd, None);
        assert!(!output.current.totals.pricing_complete);
    }

    #[test]
    fn project_breakdowns_partition_receipts_across_providers_and_periods() {
        let receipt = |timestamp, model, input, project| {
            let mut receipt = response(Some(timestamp), model, input);
            receipt.project = project;
            receipt
        };
        let alpha = ResponseProject::Known("/work/alpha".into());
        let beta = ResponseProject::Known("/work/beta".into());
        let sources = vec![
            source(
                Provider::Claude,
                vec![
                    receipt(
                        "2026-12-01T12:00:00Z",
                        "claude-sonnet-4-5",
                        100_000,
                        beta.clone(),
                    ),
                    receipt(
                        "2026-12-02T00:00:00Z",
                        "claude-sonnet-4-5",
                        200_000,
                        alpha.clone(),
                    ),
                    receipt("2026-12-02T12:00:00Z", "claude-sonnet-4-5", 300_000, beta),
                    receipt(
                        "2026-12-02T13:00:00Z",
                        "claude-sonnet-4-5",
                        10_000,
                        ResponseProject::Unknown,
                    ),
                    receipt(
                        "2026-12-02T14:00:00Z",
                        "claude-sonnet-4-5",
                        20_000,
                        ResponseProject::Ambiguous,
                    ),
                    receipt(
                        "2026-12-03T00:00:00Z",
                        "claude-sonnet-4-5",
                        9_000_000,
                        alpha.clone(),
                    ),
                ],
                Vec::new(),
            ),
            source(
                Provider::Codex,
                vec![receipt("2026-12-02T12:00:00Z", "gpt-4.1", 400_000, alpha)],
                Vec::new(),
            ),
        ];
        let output = report(sources, 20);
        assert_eq!(output.current.projects.len(), 4);
        assert!(output.current.totals.coverage_complete);
        assert!(!output.current.project_attribution_complete);
        assert!(
            output
                .current
                .projects
                .iter()
                .all(|row| !row.totals.coverage_complete)
        );
        let alpha = &output.current.projects[0];
        assert_eq!(alpha.project_path.as_deref(), Some("/work/alpha"));
        assert_eq!(alpha.providers, ["claude", "codex"]);
        assert_eq!(alpha.totals.session_count, Some(2));
        assert_eq!(alpha.totals.response_count, Some(2));
        assert_eq!(alpha.totals.total_tokens, Some(600_000));
        assert!((alpha.totals.known_cost_usd.unwrap() - 1.4).abs() < 1e-10);
        assert_eq!(output.current.totals.session_count, Some(2));
        assert_eq!(
            output
                .current
                .projects
                .iter()
                .filter_map(|row| row.totals.total_tokens)
                .sum::<i64>(),
            output.current.totals.total_tokens.unwrap()
        );
        assert_eq!(output.previous.projects.len(), 1);
        assert_eq!(
            output.previous.projects[0].project_path.as_deref(),
            Some("/work/beta")
        );
        assert!(output.previous.project_attribution_complete);
        assert!(output.previous.projects[0].totals.coverage_complete);
        assert_eq!(
            output.previous.projects[0].totals.total_tokens,
            Some(100_000)
        );
    }
}
