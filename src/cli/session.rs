//! Session cost attribution command.
//!
//! Implements `caut session` to show session, project, model and time cost breakdowns
//! from Claude Code, Codex and Gemini CLI session logs.

use crate::cli::args::{OutputFormat, SessionArgs, SessionTimeGrouping};
use crate::core::pricing::{PricingTable, SessionCostCalculator, SessionModelCost};
use crate::core::provider::Provider;
use crate::core::session_logs::{ResponseProject, SessionLogFinder, SessionUsage};
use crate::error::{CautError, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Event-time bounds for the report. An absent bound means unrestricted history.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPeriod {
    pub start_inclusive: Option<DateTime<Utc>>,
    pub end_exclusive: Option<DateTime<Utc>>,
}

impl SessionPeriod {
    fn from_args(args: &SessionArgs, now: DateTime<Utc>) -> Result<Self> {
        if args.today && (args.since.is_some() || args.until.is_some()) {
            return Err(CautError::Config(
                "--today cannot be combined with --since or --until".to_string(),
            ));
        }
        let period = if args.today {
            Self {
                start_inclusive: Some(local_midnight(now.with_timezone(&Local).date_naive())?),
                end_exclusive: Some(now),
            }
        } else if args.since.is_some() || args.until.is_some() {
            Self {
                start_inclusive: args
                    .since
                    .as_deref()
                    .map(|value| parse_boundary(value, false))
                    .transpose()?,
                end_exclusive: Some(
                    args.until
                        .as_deref()
                        .map(|value| parse_boundary(value, true))
                        .transpose()?
                        .unwrap_or(now),
                ),
            }
        } else if args.id.is_some() || args.list {
            Self::default()
        } else {
            Self {
                start_inclusive: Some(
                    now - if args.by_project || args.by_model || args.by_time.is_some() {
                        Duration::days(30)
                    } else {
                        Duration::hours(24)
                    },
                ),
                end_exclusive: Some(now),
            }
        };
        if let (Some(start), Some(end)) = (period.start_inclusive, period.end_exclusive)
            && start >= end
        {
            return Err(CautError::Config(
                "Start date (--since) must be before end date (--until)".to_string(),
            ));
        }
        Ok(period)
    }

    const fn is_bounded(&self) -> bool {
        self.start_inclusive.is_some() || self.end_exclusive.is_some()
    }
}

fn local_midnight(date: NaiveDate) -> Result<DateTime<Utc>> {
    date.and_hms_opt(0, 0, 0)
        .and_then(|midnight| Local.from_local_datetime(&midnight).single())
        .map(|time| time.with_timezone(&Utc))
        .ok_or_else(|| {
            CautError::Config(format!(
                "Local midnight on {date} is ambiguous or unavailable; use an RFC 3339 timestamp with an explicit offset"
            ))
        })
}

fn parse_boundary(value: &str, end: bool) -> Result<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        CautError::Config(format!(
            "Invalid session date '{value}'; use YYYY-MM-DD or an RFC 3339 timestamp"
        ))
    })?;
    let date = if end {
        date.succ_opt()
            .ok_or_else(|| CautError::Config("Session end date is out of range".to_string()))?
    } else {
        date
    };
    local_midnight(date)
}

/// Single session summary for output.
#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub provider: String,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_minutes: Option<i64>,
    pub total_cost_usd: f64,
    /// Portion of the estimated total attributable to unknown model prices.
    pub fallback_cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models_used: Vec<String>,
    /// Per-response model attribution for detailed session or model reports.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_breakdown: BTreeMap<String, SessionModelCost>,
    pub primary_model: String,
    pub confidence: String,
    /// Whether all selected responses establish one project, several projects,
    /// partial evidence, no evidence, or conflicting replay evidence.
    pub project_attribution: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
}

impl SessionSummary {
    fn from_usage(
        usage: &SessionUsage,
        provider: Provider,
        calc: &SessionCostCalculator,
        detailed: bool,
    ) -> Self {
        let mut model_breakdown = BTreeMap::new();
        let cost = calc.calculate_with_models(usage, detailed.then_some(&mut model_breakdown));

        let duration_minutes = match (usage.started_at, usage.ended_at) {
            (Some(start), Some(end)) => Some((end - start).num_minutes()),
            _ => None,
        };

        let mut models: Vec<String> = usage.models_used.iter().cloned().collect();
        models.sort();
        let project_attribution = usage.project_attribution();
        let project_path = (project_attribution == "known")
            .then(|| usage.responses.first().and_then(|row| row.project.path()))
            .flatten()
            .map(|path| path.display().to_string());

        Self {
            session_id: usage.session_id.clone(),
            provider: provider.cli_name().to_string(),
            started_at: usage.started_at,
            ended_at: usage.ended_at,
            duration_minutes,
            total_cost_usd: cost.total_usd,
            fallback_cost_usd: cost.fallback_cost_usd,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            models_used: models,
            model_breakdown,
            primary_model: cost.model,
            confidence: cost.confidence.description().to_string(),
            project_attribution,
            project_path,
        }
    }
}

/// Output payload for session command.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOutput {
    pub schema_version: &'static str,
    pub generated_at: DateTime<Utc>,
    pub command: &'static str,
    pub period: SessionPeriod,
    /// False when discovery, damaged records or undated responses hide usage.
    /// Numeric values then describe observed subtotals, not complete totals.
    pub coverage_complete: bool,
    /// False when included usage cannot be assigned to a known project.
    /// This does not invalidate provider-wide token or cost totals.
    pub project_attribution_complete: bool,
    pub sessions: Vec<SessionSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<TimeActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<SessionTotals>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Aggregate totals for multiple sessions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTotals {
    pub session_count: usize,
    pub total_cost_usd: f64,
    /// Portion of the estimated total attributable to unknown model prices.
    pub fallback_cost_usd: f64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_cache_creation_tokens: i64,
    pub total_duration_minutes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_hour_usd: Option<f64>,
}

/// Combined cost for one project across providers and logical sessions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    pub project_path: Option<String>,
    pub attribution: &'static str,
    pub providers: Vec<String>,
    pub coverage_complete: bool,
    #[serde(flatten)]
    pub totals: SessionTotals,
}

/// Attributed usage for one provider and recorded model across logical sessions.
///
/// A session using several models contributes once to each model's session count;
/// its individual responses and token costs belong only to their recorded model.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSummary {
    pub provider: String,
    pub model: String,
    pub session_count: usize,
    pub response_count: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_cost_usd: f64,
    pub fallback_cost_usd: f64,
}

/// Actual receipt activity grouped by a UTC calendar component.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeActivity {
    pub group_by: SessionTimeGrouping,
    pub timezone: &'static str,
    /// These responses cannot be assigned to a calendar bucket or date range.
    pub undated_response_count: usize,
    /// Only buckets with dated observations are included; missing data is not zero.
    pub buckets: Vec<TimeBucketSummary>,
}

/// Each response belongs to one bucket, but a session can span several buckets.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeBucketSummary {
    /// Hour 0..23, or weekday 0..6 with Monday first.
    pub index: u32,
    pub label: String,
    pub session_count: usize,
    pub response_count: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub known_cost_usd: f64,
    pub fallback_cost_usd: f64,
    pub total_cost_usd: f64,
    pub pricing_complete: bool,
}

/// Build session output data without rendering.
///
/// This is the shared data-building logic used by both `execute` (the CLI
/// command) and `serve` (the background daemon).
///
/// # Errors
/// Returns an error for invalid dates, session selection or pricing settings.
/// Source failures remain in the report with incomplete coverage.
pub fn build_session_output(args: &SessionArgs) -> Result<SessionOutput> {
    let finder = SessionLogFinder::new()?;
    build_session_output_with(args, &finder, Utc::now())
}

/// Build the daemon's recent-session report for its exact provider selection.
/// An empty selection is intentionally empty; it never falls back to all logs.
pub(crate) fn build_session_output_for_providers(providers: &[Provider]) -> Result<SessionOutput> {
    if providers
        .iter()
        .any(|provider| !provider.supports_cost_scan())
    {
        return Err(CautError::Config(
            "Session reports require local cost providers".into(),
        ));
    }
    let finder = SessionLogFinder::new()?;
    build_session_output_selected(&SessionArgs::default(), &finder, Utc::now(), providers)
}

fn build_session_output_with(
    args: &SessionArgs,
    finder: &SessionLogFinder,
    now: DateTime<Utc>,
) -> Result<SessionOutput> {
    let providers = validate_session_selection(args)?;
    build_session_output_selected(args, finder, now, &providers)
}

fn build_session_output_selected(
    args: &SessionArgs,
    finder: &SessionLogFinder,
    now: DateTime<Utc>,
    providers: &[Provider],
) -> Result<SessionOutput> {
    let period = SessionPeriod::from_args(args, now)?;

    let mut errors = Vec::new();
    let calculator = SessionCostCalculator::with_pricing(PricingTable::configured()?);
    let usages = collect_selected_sessions(providers, finder, args.id.as_deref(), &mut errors)?;

    let mut sessions = Vec::new();
    let mut project_sessions = Vec::new();
    let mut time_buckets = BTreeMap::new();
    let mut undated_by_provider = BTreeMap::new();
    for (provider, mut usage) in usages {
        if (period.is_bounded() || args.by_time.is_some())
            && !retain_period_usage(&mut usage, provider, &period, &mut undated_by_provider)
        {
            continue;
        }
        if args.by_project {
            for (project, part) in usage.project_usages() {
                project_sessions.push((
                    project,
                    SessionSummary::from_usage(&part, provider, &calculator, false),
                ));
            }
        }
        if let Some(group_by) = args.by_time {
            aggregate_time_activity(&usage, group_by, &calculator, &mut time_buckets);
        }
        sessions.push(SessionSummary::from_usage(
            &usage,
            provider,
            &calculator,
            args.id.is_some() || args.by_model,
        ));
    }
    let undated_response_count = undated_by_provider
        .values()
        .fold(0_usize, |total, count| total.saturating_add(*count));
    errors.extend(undated_by_provider.into_iter().map(|(provider, undated)| {
        format!("{provider}: omitted {undated} response(s) without timestamps from the selected period; use --list or --id without dates to inspect all available responses")
    }));
    if let Some(id) = args.id.as_deref()
        && sessions.is_empty()
    {
        return Err(CautError::Config(format!(
            "No session matches ID '{id}' in the selected period"
        )));
    }

    // Sort by end time (most recent first)
    sessions.sort_by(|a, b| {
        b.ended_at
            .cmp(&a.ended_at)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    // Apply limit for list mode
    if args.list && sessions.len() > args.limit {
        sessions.truncate(args.limit);
    }

    let totals = selection_totals(&sessions, args, &period);
    let project_attribution_complete = sessions
        .iter()
        .all(|session| matches!(session.project_attribution, "known" | "mixed"));
    let projects = if args.by_project {
        aggregate_projects(
            &project_sessions,
            errors.is_empty() && project_attribution_complete,
        )
    } else {
        Vec::new()
    };
    let models = if args.by_model {
        aggregate_models(&sessions)
    } else {
        Vec::new()
    };

    Ok(SessionOutput {
        schema_version: "caut.v1",
        generated_at: now,
        command: "session",
        period,
        coverage_complete: errors.is_empty(),
        project_attribution_complete,
        sessions,
        projects,
        models,
        activity: args.by_time.map(|group_by| TimeActivity {
            group_by,
            timezone: "UTC",
            undated_response_count,
            buckets: time_buckets.into_values().collect(),
        }),
        totals,
        errors,
    })
}

fn selection_totals(
    sessions: &[SessionSummary],
    args: &SessionArgs,
    period: &SessionPeriod,
) -> Option<SessionTotals> {
    (sessions.len() > 1
        || args.list
        || args.today
        || args.by_project
        || args.by_model
        || args.by_time.is_some()
        || period.is_bounded())
    .then(|| calculate_totals(sessions))
}

fn retain_period_usage(
    usage: &mut SessionUsage,
    provider: Provider,
    period: &SessionPeriod,
    undated_by_provider: &mut BTreeMap<String, usize>,
) -> bool {
    let undated = usage.retain_response_period(period.start_inclusive, period.end_exclusive);
    if undated > 0 {
        let count = undated_by_provider
            .entry(provider.cli_name().to_string())
            .or_default();
        *count = count.saturating_add(undated);
    }
    !usage.responses.is_empty()
}

fn validate_session_selection(args: &SessionArgs) -> Result<Vec<Provider>> {
    if [
        args.id.is_some(),
        args.list,
        args.by_project,
        args.by_model,
        args.by_time.is_some(),
    ]
    .into_iter()
    .filter(|selected| *selected)
    .count()
        > 1
    {
        return Err(CautError::Config(
            "Choose only one of --id, --list, --by-project, --by-model, or --by-time".to_string(),
        ));
    }
    if args.id.as_deref().is_some_and(|id| id.trim().is_empty()) {
        return Err(CautError::Config("Session ID cannot be empty".to_string()));
    }
    if args.list && args.limit == 0 {
        return Err(CautError::Config(
            "--limit must be greater than zero".to_string(),
        ));
    }

    let providers = match &args.provider {
        Some(name) => vec![Provider::from_cli_name(name)?],
        None => vec![Provider::Claude, Provider::Codex, Provider::Gemini],
    };
    if let Some(provider) = providers
        .iter()
        .find(|provider| !provider.supports_cost_scan())
    {
        return Err(CautError::Config(format!(
            "Session logs not supported for provider: {}",
            provider.cli_name()
        )));
    }
    Ok(providers)
}

fn collect_selected_sessions(
    providers: &[Provider],
    finder: &SessionLogFinder,
    id: Option<&str>,
    errors: &mut Vec<String>,
) -> Result<Vec<(Provider, SessionUsage)>> {
    let mut usages = Vec::new();
    for &provider in providers {
        usages.extend(collect_provider_sessions(provider, finder, errors));
    }
    select_session_id(&mut usages, id).map_err(|error| {
        if errors.is_empty() {
            error
        } else {
            CautError::Config(format!(
                "{error}; source coverage is incomplete: {}",
                errors.join("; ")
            ))
        }
    })?;
    Ok(usages)
}

fn collect_provider_sessions(
    provider: Provider,
    finder: &SessionLogFinder,
    errors: &mut Vec<String>,
) -> Vec<(Provider, SessionUsage)> {
    // A file's mtime says when it was copied or resumed, not when its tokens
    // were consumed. Read all fragments before deduplication and filtering.
    let (sessions, issues) = finder.scan_sessions(provider);
    errors.extend(
        issues
            .into_iter()
            .map(|issue| format!("{}: {issue}", provider.cli_name())),
    );
    sessions
        .into_iter()
        .map(|usage| (provider, usage))
        .collect()
}

fn select_session_id(sessions: &mut Vec<(Provider, SessionUsage)>, id: Option<&str>) -> Result<()> {
    let Some(id) = id else {
        return Ok(());
    };
    // Resolve against complete histories so date filters cannot substitute
    // another session or hide an ambiguous partial ID.
    let has_exact_match = sessions.iter().any(|(_, session)| session.session_id == id);
    sessions.retain(|(_, session)| {
        if has_exact_match {
            session.session_id == id
        } else {
            session.session_id.contains(id)
        }
    });
    match sessions.len() {
        0 => Err(CautError::Config(format!(
            "No session matches ID '{id}' in the selected period"
        ))),
        1 => Ok(()),
        _ => Err(CautError::Config(format!(
            "Session ID '{id}' matches multiple sessions; use the full ID and --provider"
        ))),
    }
}

fn aggregate_projects(
    sessions: &[(ResponseProject, SessionSummary)],
    coverage_complete: bool,
) -> Vec<ProjectSummary> {
    let mut grouped = BTreeMap::<ResponseProject, Vec<SessionSummary>>::new();
    for (project, session) in sessions {
        grouped
            .entry(project.clone())
            .or_default()
            .push(session.clone());
    }
    let mut projects: Vec<_> = grouped
        .into_iter()
        .map(|(project, sessions)| {
            let providers: BTreeSet<_> = sessions
                .iter()
                .map(|session| session.provider.clone())
                .collect();
            ProjectSummary {
                project_path: project.path().map(|path| path.display().to_string()),
                attribution: project.status(),
                providers: providers.into_iter().collect(),
                coverage_complete,
                totals: calculate_totals(&sessions),
            }
        })
        .collect();
    projects.sort_by(|a, b| {
        b.totals
            .total_cost_usd
            .total_cmp(&a.totals.total_cost_usd)
            .then_with(|| a.project_path.cmp(&b.project_path))
            .then_with(|| a.attribution.cmp(b.attribution))
    });
    projects
}

fn aggregate_time_activity(
    usage: &SessionUsage,
    group_by: SessionTimeGrouping,
    calculator: &SessionCostCalculator,
    buckets: &mut BTreeMap<u32, TimeBucketSummary>,
) {
    // Split each already deduplicated session by response time. A response's
    // own model, tariff date and service tier remain intact for pricing.
    let mut grouped = BTreeMap::<u32, (String, SessionUsage)>::new();
    for response in &usage.responses {
        let Some(timestamp) = response.timestamp else {
            continue;
        };
        let index = match group_by {
            SessionTimeGrouping::Hour => timestamp.hour(),
            SessionTimeGrouping::Weekday => timestamp.weekday().num_days_from_monday(),
        };
        let (_, part) = grouped.entry(index).or_insert_with(|| {
            let label = match group_by {
                SessionTimeGrouping::Hour => format!("{index:02}:00"),
                SessionTimeGrouping::Weekday => timestamp.format("%A").to_string(),
            };
            (
                label,
                SessionUsage {
                    session_id: usage.session_id.clone(),
                    ..SessionUsage::default()
                },
            )
        });
        part.responses.push(response.clone());
    }
    for (index, (label, mut part)) in grouped {
        part.refresh_totals();
        let cost = calculator.calculate(&part);
        let row = buckets.entry(index).or_insert_with(|| TimeBucketSummary {
            index,
            label,
            pricing_complete: true,
            ..TimeBucketSummary::default()
        });
        row.session_count = row.session_count.saturating_add(1);
        row.response_count = row.response_count.saturating_add(part.responses.len());
        row.input_tokens = row.input_tokens.saturating_add(part.input_tokens);
        row.output_tokens = row.output_tokens.saturating_add(part.output_tokens);
        row.cache_read_tokens = row.cache_read_tokens.saturating_add(part.cache_read_tokens);
        row.cache_creation_tokens = row
            .cache_creation_tokens
            .saturating_add(part.cache_creation_tokens);
        row.total_tokens = row
            .total_tokens
            .saturating_add(part.input_tokens)
            .saturating_add(part.output_tokens)
            .saturating_add(part.cache_read_tokens)
            .saturating_add(part.cache_creation_tokens);
        row.known_cost_usd += (cost.total_usd - cost.fallback_cost_usd).max(0.0);
        row.fallback_cost_usd += cost.fallback_cost_usd;
        row.total_cost_usd += cost.total_usd;
        row.pricing_complete &= cost.model_known;
    }
}

fn aggregate_models(sessions: &[SessionSummary]) -> Vec<ModelSummary> {
    let mut grouped = BTreeMap::<(String, String), ModelSummary>::new();
    for session in sessions {
        for (model, usage) in &session.model_breakdown {
            let row = grouped
                .entry((session.provider.clone(), model.clone()))
                .or_insert_with(|| ModelSummary {
                    provider: session.provider.clone(),
                    model: model.clone(),
                    ..ModelSummary::default()
                });
            row.session_count += 1;
            row.response_count = row.response_count.saturating_add(usage.responses);
            row.input_tokens = row.input_tokens.saturating_add(usage.input_tokens);
            row.output_tokens = row.output_tokens.saturating_add(usage.output_tokens);
            row.cache_read_tokens = row
                .cache_read_tokens
                .saturating_add(usage.cache_read_tokens);
            row.cache_creation_tokens = row
                .cache_creation_tokens
                .saturating_add(usage.cache_creation_tokens);
            row.total_cost_usd += usage.total_cost_usd;
            row.fallback_cost_usd += usage.fallback_cost_usd;
        }
    }
    let mut models: Vec<_> = grouped.into_values().collect();
    models.sort_by(|a, b| {
        b.total_cost_usd
            .total_cmp(&a.total_cost_usd)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.model.cmp(&b.model))
    });
    models
}

/// Execute the session command.
///
/// # Errors
/// Returns an error for invalid report arguments or output serialization.
/// Source failures remain visible alongside any successfully read sessions.
pub async fn execute(
    args: &SessionArgs,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    let output = build_session_output(args)?;

    // Render output
    match format {
        OutputFormat::Json => {
            let json = if pretty {
                serde_json::to_string_pretty(&output)?
            } else {
                serde_json::to_string(&output)?
            };
            println!("{json}");
        }
        OutputFormat::Md => {
            println!("{}", render_markdown(&output));
        }
        OutputFormat::Human => {
            println!("{}", render_human(&output, no_color));
        }
    }

    Ok(())
}

/// Calculate aggregate totals.
fn calculate_totals(sessions: &[SessionSummary]) -> SessionTotals {
    let total_cost_usd: f64 = sessions.iter().map(|s| s.total_cost_usd).sum();
    let total_input_tokens = sessions
        .iter()
        .fold(0_i64, |total, s| total.saturating_add(s.input_tokens));
    let total_output_tokens = sessions
        .iter()
        .fold(0_i64, |total, s| total.saturating_add(s.output_tokens));
    let total_cache_read_tokens = sessions
        .iter()
        .fold(0_i64, |total, s| total.saturating_add(s.cache_read_tokens));
    let total_cache_creation_tokens = sessions.iter().fold(0_i64, |total, s| {
        total.saturating_add(s.cache_creation_tokens)
    });
    let total_duration_minutes = sessions
        .iter()
        .filter_map(|s| s.duration_minutes)
        .fold(0_i64, i64::saturating_add);

    let cost_per_hour_usd = if total_duration_minutes > 0 {
        #[allow(clippy::cast_precision_loss)] // duration in minutes fits in f64
        let hours = total_duration_minutes as f64 / 60.0;
        Some(total_cost_usd / hours)
    } else {
        None
    };

    SessionTotals {
        session_count: sessions.len(),
        total_cost_usd,
        fallback_cost_usd: sessions.iter().map(|s| s.fallback_cost_usd).sum(),
        total_input_tokens,
        total_output_tokens,
        total_cache_read_tokens,
        total_cache_creation_tokens,
        total_duration_minutes,
        cost_per_hour_usd,
    }
}

/// Render human-readable output.
fn render_human(output: &SessionOutput, no_color: bool) -> String {
    use std::fmt::Write;
    let mut buf = String::new();
    render_coverage(&mut buf, output);

    if output.sessions.is_empty() && output.activity.is_none() {
        writeln!(buf, "No sessions found in the specified time range.").ok();
        writeln!(buf, "\nTip: Use --today to show all sessions from today,").ok();
        writeln!(buf, "     or --list to show recent sessions.").ok();
        render_warnings(&mut buf, &output.errors);
        return buf;
    }

    // Header
    let title = if output.activity.is_some() {
        "Session Activity"
    } else if output.sessions.len() == 1 {
        "Session Summary"
    } else {
        "Session Summaries"
    };

    if no_color {
        writeln!(buf, "=== {title} ===\n").ok();
    } else {
        writeln!(buf, "\x1b[1;36m=== {title} ===\x1b[0m\n").ok();
    }

    render_period(&mut buf, &output.period);

    if let Some(activity) = &output.activity {
        render_human_activity(&mut buf, activity);
    } else if !output.models.is_empty() {
        render_human_models(&mut buf, &output.models);
    } else if output.projects.is_empty() {
        for session in &output.sessions {
            render_session(&mut buf, session, no_color);
            writeln!(buf).ok();
        }
    } else {
        writeln!(buf, "Cost by Project\n").ok();
        for project in &output.projects {
            let subtotal = if project.coverage_complete { "" } else { "≥" };
            let qualifier = if project.totals.fallback_cost_usd > 0.0 {
                " (includes fallback pricing)"
            } else {
                ""
            };
            writeln!(
                buf,
                "{}",
                crate::render::safe_text(project_label(project), false)
            )
            .ok();
            writeln!(
                buf,
                "  {} sessions | {subtotal}${:.2}{qualifier} | {}",
                project.totals.session_count,
                project.totals.total_cost_usd,
                project.providers.join(", ")
            )
            .ok();
            writeln!(
                buf,
                "  Recorded duration: {}h {}m",
                project.totals.total_duration_minutes / 60,
                project.totals.total_duration_minutes % 60
            )
            .ok();
        }
        writeln!(
            buf,
            "\nA session spanning projects counts once in each project row.\n"
        )
        .ok();
    }

    // Totals if available
    if let Some(ref totals) = output.totals {
        render_totals(&mut buf, totals, no_color);
    }

    // Errors
    render_warnings(&mut buf, &output.errors);

    buf
}

fn render_period(buf: &mut String, period: &SessionPeriod) {
    use std::fmt::Write;
    if period.is_bounded() {
        let start = period.start_inclusive.map_or_else(
            || "earliest recorded usage".to_string(),
            |date| date.to_rfc3339(),
        );
        let end = period.end_exclusive.map_or_else(
            || "latest recorded usage".to_string(),
            |date| date.to_rfc3339(),
        );
        writeln!(buf, "Usage period: {start} to {end} (end exclusive).\nCosts and durations describe the included responses.\n").ok();
    } else {
        writeln!(buf, "Recorded sessions across all available history.\n").ok();
    }
}

const fn activity_heading(activity: &TimeActivity) -> &'static str {
    match activity.group_by {
        SessionTimeGrouping::Hour => "Usage by Hour of Day (UTC)",
        SessionTimeGrouping::Weekday => "Usage by Weekday (UTC)",
    }
}

fn render_activity_notes(buf: &mut String) {
    use std::fmt::Write;
    writeln!(
        buf,
        "\nOnly buckets with dated responses are shown, combined across the selected period. A session spanning buckets counts once in each row. Costs are token-price estimates; known and fallback pricing are shown separately.\n"
    )
    .ok();
}

fn render_human_activity(buf: &mut String, activity: &TimeActivity) {
    use std::fmt::Write;
    writeln!(buf, "{}\n", activity_heading(activity)).ok();
    if activity.buckets.is_empty() {
        writeln!(buf, "No dated responses found in the selected period.").ok();
    }
    for bucket in &activity.buckets {
        writeln!(
            buf,
            "{}: ${:.4} estimated (${:.4} known + ${:.4} fallback)",
            bucket.label, bucket.total_cost_usd, bucket.known_cost_usd, bucket.fallback_cost_usd
        )
        .ok();
        writeln!(
            buf,
            "  {} sessions | {} responses | {} in / {} out / {} cache read / {} cache write",
            bucket.session_count,
            bucket.response_count,
            bucket.input_tokens,
            bucket.output_tokens,
            bucket.cache_read_tokens,
            bucket.cache_creation_tokens
        )
        .ok();
        if !bucket.pricing_complete {
            writeln!(
                buf,
                "  Some responses lack a known price; fallback estimates are included."
            )
            .ok();
        }
    }
    render_activity_notes(buf);
}

fn render_human_models(buf: &mut String, models: &[ModelSummary]) {
    use std::fmt::Write;
    writeln!(buf, "Usage by Model\n").ok();
    for model in models {
        let fallback = if model.fallback_cost_usd > 0.0 {
            " (includes fallback pricing)"
        } else {
            ""
        };
        writeln!(
            buf,
            "[{}] {}: ${:.4}{fallback}",
            crate::render::safe_text(&model.provider, false),
            crate::render::safe_text(&model.model, false),
            model.total_cost_usd
        )
        .ok();
        writeln!(
            buf,
            "  {} sessions | {} responses | {} in / {} out / {} cache read / {} cache write",
            model.session_count,
            model.response_count,
            model.input_tokens,
            model.output_tokens,
            model.cache_read_tokens,
            model.cache_creation_tokens
        )
        .ok();
    }
    writeln!(
        buf,
        "\nA session using multiple models counts once in each model row.\n"
    )
    .ok();
}

fn render_coverage(buf: &mut String, output: &SessionOutput) {
    use std::fmt::Write;
    if !output.coverage_complete {
        writeln!(
            buf,
            "Partial source coverage: costs and tokens are observed subtotals; additional usage may be missing.\n"
        )
        .ok();
    }
    if !output.project_attribution_complete && !output.sessions.is_empty() {
        writeln!(
            buf,
            "Project attribution is incomplete: usage with missing or conflicting working-directory evidence remains unknown. Known project costs are observed subtotals.\n"
        )
        .ok();
    }
}

fn render_warnings(buf: &mut String, errors: &[String]) {
    use std::fmt::Write;
    if !errors.is_empty() {
        writeln!(buf, "\nWarnings:").ok();
        for error in errors {
            writeln!(buf, "  - {error}").ok();
        }
    }
}

fn render_session(buf: &mut String, session: &SessionSummary, no_color: bool) {
    use std::fmt::Write;

    let provider_display = match session.provider.as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        _ => &session.provider,
    };

    // Session header
    if no_color {
        writeln!(
            buf,
            "[{}] {} ({})",
            provider_display, session.session_id, session.confidence
        )
        .ok();
    } else {
        let color = match session.provider.as_str() {
            "claude" => "\x1b[38;5;208m", // Orange for Claude
            "codex" => "\x1b[38;5;82m",   // Green for Codex
            "gemini" => "\x1b[38;5;75m",  // Blue for Gemini
            _ => "\x1b[37m",
        };
        writeln!(
            buf,
            "{}[{}]\x1b[0m {} \x1b[2m({})\x1b[0m",
            color, provider_display, session.session_id, session.confidence
        )
        .ok();
    }

    // Time info
    if let (Some(start), Some(end)) = (session.started_at, session.ended_at) {
        let local_start = start.with_timezone(&Local);
        let local_end = end.with_timezone(&Local);
        let duration = session.duration_minutes.unwrap_or(0);

        write!(
            buf,
            "  Time: {} - {}",
            local_start.format("%Y-%m-%d %H:%M"),
            local_end.format("%Y-%m-%d %H:%M")
        )
        .ok();

        if duration > 0 {
            let hours = duration / 60;
            let mins = duration % 60;
            if hours > 0 {
                writeln!(buf, " ({hours}h {mins}m)").ok();
            } else {
                writeln!(buf, " ({mins}m)").ok();
            }
        } else {
            writeln!(buf).ok();
        }
    }

    // Cost
    if no_color {
        writeln!(buf, "  Cost: ${:.2}", session.total_cost_usd).ok();
    } else {
        let cost_color = if session.total_cost_usd > 5.0 {
            "\x1b[31m" // Red for expensive
        } else if session.total_cost_usd > 1.0 {
            "\x1b[33m" // Yellow for moderate
        } else {
            "\x1b[32m" // Green for cheap
        };
        writeln!(
            buf,
            "  Cost: {}${:.2}\x1b[0m",
            cost_color, session.total_cost_usd
        )
        .ok();
    }

    // Tokens
    let total_tokens = session
        .input_tokens
        .saturating_add(session.output_tokens)
        .saturating_add(session.cache_read_tokens)
        .saturating_add(session.cache_creation_tokens);
    #[allow(clippy::cast_precision_loss)] // token counts fit in f64
    let total_tokens_k = total_tokens as f64 / 1000.0;
    writeln!(
        buf,
        "  Tokens: {}K in / {}K out ({:.0}K total)",
        session.input_tokens / 1000,
        session.output_tokens / 1000,
        total_tokens_k
    )
    .ok();

    // Cache tokens if present
    if session.cache_read_tokens > 0 || session.cache_creation_tokens > 0 {
        writeln!(
            buf,
            "  Cache: {}K read / {}K created",
            session.cache_read_tokens / 1000,
            session.cache_creation_tokens / 1000
        )
        .ok();
    }

    render_session_models(buf, session);
    render_session_project(buf, session);
}

fn render_session_project(buf: &mut String, session: &SessionSummary) {
    use std::fmt::Write;

    // A session summary may describe several projects, but never borrows the
    // last cwd for all of its earlier response costs.
    if let Some(ref project) = session.project_path {
        // Show just the project name, not full path
        let project_name = std::path::Path::new(project)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(project);
        writeln!(
            buf,
            "  Project: {}",
            crate::render::safe_text(project_name, false)
        )
        .ok();
    } else {
        let description = match session.project_attribution {
            "mixed" => "multiple projects; use --by-project for the breakdown",
            "partial" => "partly unknown; use --by-project for the breakdown",
            "ambiguous" => "unknown (conflicting response metadata)",
            _ => "unknown",
        };
        writeln!(buf, "  Project: {description}").ok();
    }
}

fn render_session_models(buf: &mut String, session: &SessionSummary) {
    use std::fmt::Write;

    writeln!(buf, "  Model: {}", session.primary_model).ok();
    for (model, usage) in &session.model_breakdown {
        let fallback = if usage.fallback_cost_usd > 0.0 {
            " (fallback estimate)"
        } else {
            ""
        };
        writeln!(
            buf,
            "    {model}: ${:.4}{fallback} | {} responses | {} in / {} out / {} cache read / {} cache write",
            usage.total_cost_usd, usage.responses, usage.input_tokens, usage.output_tokens,
            usage.cache_read_tokens, usage.cache_creation_tokens
        )
        .ok();
    }
}

fn render_totals(buf: &mut String, totals: &SessionTotals, no_color: bool) {
    use std::fmt::Write;

    if no_color {
        writeln!(buf, "--- Totals ---").ok();
    } else {
        writeln!(buf, "\x1b[1m--- Totals ---\x1b[0m").ok();
    }

    writeln!(buf, "  Sessions: {}", totals.session_count).ok();
    writeln!(buf, "  Total Cost: ${:.2}", totals.total_cost_usd).ok();

    let total_tokens = totals
        .total_input_tokens
        .saturating_add(totals.total_output_tokens)
        .saturating_add(totals.total_cache_read_tokens)
        .saturating_add(totals.total_cache_creation_tokens);
    #[allow(clippy::cast_precision_loss)] // token counts fit in f64
    let total_tokens_k = total_tokens as f64 / 1000.0;
    writeln!(buf, "  Total Tokens: {total_tokens_k:.0}K").ok();

    if totals.total_duration_minutes > 0 {
        let hours = totals.total_duration_minutes / 60;
        let mins = totals.total_duration_minutes % 60;
        writeln!(buf, "  Total Time: {hours}h {mins}m").ok();
    }

    if let Some(cost_per_hour) = totals.cost_per_hour_usd {
        writeln!(buf, "  Avg Cost/Hour: ${cost_per_hour:.2}").ok();
    }
}

/// Render Markdown output.
fn render_markdown(output: &SessionOutput) -> String {
    use std::fmt::Write;
    let mut buf = String::new();

    writeln!(buf, "# Session Summary\n").ok();
    render_coverage(&mut buf, output);
    writeln!(
        buf,
        "Generated: {}\n",
        output.generated_at.format("%Y-%m-%d %H:%M:%S UTC")
    )
    .ok();

    if output.sessions.is_empty() && output.activity.is_none() {
        writeln!(buf, "No sessions found.\n").ok();
        render_warnings(&mut buf, &output.errors);
        return buf;
    }

    render_period(&mut buf, &output.period);
    render_markdown_projects(&mut buf, &output.projects);

    if let Some(activity) = &output.activity {
        render_markdown_activity(&mut buf, activity);
    } else if output.models.is_empty() {
        render_markdown_sessions(&mut buf, &output.sessions);
    } else {
        render_markdown_model_summary(&mut buf, &output.models);
    }

    // Totals
    if let Some(ref totals) = output.totals {
        writeln!(buf, "\n## Totals\n").ok();
        writeln!(buf, "- **Sessions**: {}", totals.session_count).ok();
        writeln!(buf, "- **Total Cost**: ${:.2}", totals.total_cost_usd).ok();
        #[allow(clippy::cast_precision_loss)] // token counts fit in f64
        let total_tokens_k = totals
            .total_input_tokens
            .saturating_add(totals.total_output_tokens)
            .saturating_add(totals.total_cache_read_tokens)
            .saturating_add(totals.total_cache_creation_tokens) as f64
            / 1000.0;
        writeln!(buf, "- **Total Tokens**: {total_tokens_k:.0}K").ok();
        if totals.total_duration_minutes > 0 {
            writeln!(
                buf,
                "- **Total Time**: {} minutes",
                totals.total_duration_minutes
            )
            .ok();
        }
        if let Some(cost_per_hour) = totals.cost_per_hour_usd {
            writeln!(buf, "- **Cost/Hour**: ${cost_per_hour:.2}").ok();
        }
    }

    render_warnings(&mut buf, &output.errors);

    buf
}

fn render_markdown_activity(buf: &mut String, activity: &TimeActivity) {
    use std::fmt::Write;
    writeln!(buf, "## {}\n", activity_heading(activity)).ok();
    if activity.buckets.is_empty() {
        writeln!(buf, "No dated responses found in the selected period.").ok();
    } else {
        writeln!(
            buf,
            "| Time (UTC) | Sessions | Responses | Input | Output | Cache read | Cache write | Known estimate | Fallback estimate | Total estimate |"
        )
        .ok();
        writeln!(
            buf,
            "|------------|----------|-----------|-------|--------|------------|-------------|----------------|-------------------|----------------|"
        )
        .ok();
        for bucket in &activity.buckets {
            writeln!(
                buf,
                "| {} | {} | {} | {} | {} | {} | {} | ${:.4} | ${:.4} | ${:.4} |",
                bucket.label,
                bucket.session_count,
                bucket.response_count,
                bucket.input_tokens,
                bucket.output_tokens,
                bucket.cache_read_tokens,
                bucket.cache_creation_tokens,
                bucket.known_cost_usd,
                bucket.fallback_cost_usd,
                bucket.total_cost_usd
            )
            .ok();
        }
        if activity
            .buckets
            .iter()
            .any(|bucket| !bucket.pricing_complete)
        {
            writeln!(
                buf,
                "\nSome responses lack a known price; fallback estimates are included."
            )
            .ok();
        }
    }
    render_activity_notes(buf);
}

fn render_markdown_sessions(buf: &mut String, sessions: &[SessionSummary]) {
    use std::fmt::Write;
    writeln!(
        buf,
        "| Provider | Session | Started (UTC) | Duration | Cost | Tokens | Model |"
    )
    .ok();
    writeln!(
        buf,
        "|----------|---------|---------------|----------|------|--------|-------|"
    )
    .ok();
    for session in sessions {
        let duration = session
            .duration_minutes
            .map_or_else(|| "-".to_string(), |m| format!("{m}m"));
        let tokens = format!(
            "{}K",
            session
                .input_tokens
                .saturating_add(session.output_tokens)
                .saturating_add(session.cache_read_tokens)
                .saturating_add(session.cache_creation_tokens)
                / 1000
        );
        let short_id: String = session.session_id.chars().take(12).collect();
        let started = session.started_at.map_or_else(
            || "-".to_string(),
            |date| date.format("%Y-%m-%d %H:%M").to_string(),
        );
        writeln!(
            buf,
            "| {} | {} | {} | {} | ${:.2} | {} | {} |",
            session.provider,
            markdown_cell(&short_id),
            started,
            duration,
            session.total_cost_usd,
            tokens,
            markdown_cell(&session.primary_model)
        )
        .ok();
    }
    if let [session] = sessions
        && !session.model_breakdown.is_empty()
    {
        render_markdown_models(buf, &session.model_breakdown);
    }
}

fn render_markdown_model_summary(buf: &mut String, models: &[ModelSummary]) {
    use std::fmt::Write;
    writeln!(buf, "## Usage by Model\n").ok();
    writeln!(
        buf,
        "| Provider | Model | Sessions | Responses | Input | Output | Cache read | Cache write | Cost |"
    )
    .ok();
    writeln!(
        buf,
        "|----------|-------|----------|-----------|-------|--------|------------|-------------|------|"
    )
    .ok();
    for model in models {
        let fallback = if model.fallback_cost_usd > 0.0 {
            " (includes fallback pricing)"
        } else {
            ""
        };
        writeln!(
            buf,
            "| {} | {} | {} | {} | {} | {} | {} | {} | ${:.4}{fallback} |",
            crate::render::safe_text(&model.provider, true),
            crate::render::safe_text(&model.model, true),
            model.session_count,
            model.response_count,
            model.input_tokens,
            model.output_tokens,
            model.cache_read_tokens,
            model.cache_creation_tokens,
            model.total_cost_usd
        )
        .ok();
    }
    writeln!(
        buf,
        "\nA session using multiple models counts once in each model row.\n"
    )
    .ok();
}

fn render_markdown_models(buf: &mut String, models: &BTreeMap<String, SessionModelCost>) {
    use std::fmt::Write;
    writeln!(buf, "\n## Cost by Model\n").ok();
    writeln!(
        buf,
        "| Model | Responses | Input | Output | Cache read | Cache write | Cost |"
    )
    .ok();
    writeln!(
        buf,
        "|-------|-----------|-------|--------|------------|-------------|------|"
    )
    .ok();
    for (model, usage) in models {
        let fallback = if usage.fallback_cost_usd > 0.0 {
            " (fallback estimate)"
        } else {
            ""
        };
        writeln!(
            buf,
            "| {} | {} | {} | {} | {} | {} | ${:.4}{fallback} |",
            markdown_cell(model),
            usage.responses,
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
            usage.total_cost_usd
        )
        .ok();
    }
}

fn markdown_cell(value: &str) -> String {
    value.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn project_label(project: &ProjectSummary) -> &str {
    project
        .project_path
        .as_deref()
        .unwrap_or(if project.attribution == "ambiguous" {
            "Unknown project (conflicting evidence)"
        } else {
            "Unknown project"
        })
}

fn render_markdown_projects(buf: &mut String, projects: &[ProjectSummary]) {
    use std::fmt::Write;
    if projects.is_empty() {
        return;
    }
    writeln!(buf, "## Cost by Project\n").ok();
    writeln!(
        buf,
        "| Project | Providers | Sessions | Cost | Input | Output | Cache read | Cache write |"
    )
    .ok();
    writeln!(
        buf,
        "|---------|-----------|----------|------|-------|--------|------------|-------------|"
    )
    .ok();
    for project in projects {
        let subtotal = if project.coverage_complete { "" } else { "≥" };
        let qualifier = if project.totals.fallback_cost_usd > 0.0 {
            " (includes fallback pricing)"
        } else {
            ""
        };
        writeln!(
            buf,
            "| {} | {} | {} | {subtotal}${:.2}{qualifier} | {} | {} | {} | {} |",
            crate::render::safe_text(project_label(project), true),
            project.providers.join(", "),
            project.totals.session_count,
            project.totals.total_cost_usd,
            project.totals.total_input_tokens,
            project.totals.total_output_tokens,
            project.totals.total_cache_read_tokens,
            project.totals.total_cache_creation_tokens
        )
        .ok();
    }
    writeln!(
        buf,
        "\nA session spanning projects counts once in each project row.\n"
    )
    .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;

    fn timestamp(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn claude_record(session: &str, id: &str, time: Option<&str>, input: i64) -> String {
        json!({
            "type": "assistant", "sessionId": session, "requestId": id,
            "timestamp": time, "cwd": "/work/project",
            "message": { "id": id, "model": "claude-sonnet-4-6", "usage": {
                "input_tokens": input, "output_tokens": 100, "cache_read_input_tokens": 100
            }}
        })
        .to_string()
    }

    fn write_claude_log(root: &Path, name: &str, records: &[String]) {
        let project = root.join("projects/project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(name), records.join("\n")).unwrap();
    }

    fn fixture_finder(root: &Path) -> SessionLogFinder {
        SessionLogFinder::with_paths(root.to_path_buf(), root.to_path_buf())
    }

    #[test]
    fn damaged_session_records_preserve_costs_projects_and_replay_deduplication() {
        let temp = tempfile::tempdir().unwrap();
        let first = claude_record("recoverable", "first", Some("2026-11-20T10:00:00Z"), 1_000);
        let second = claude_record("recoverable", "second", Some("2026-11-20T10:30:00Z"), 2_000);
        write_claude_log(
            temp.path(),
            "archive.jsonl",
            &[first.clone(), second.clone()],
        );
        let path = temp.path().join("projects/project/live.jsonl");
        let mut damaged = format!("{first}\nnot-json\n").into_bytes();
        damaged.extend_from_slice(&[0xff, b'\n']);
        damaged.extend_from_slice(second.as_bytes());
        fs::write(&path, damaged).unwrap();
        let args = SessionArgs {
            provider: Some("claude".into()),
            by_project: true,
            since: Some("2026-11-20T00:00:00Z".into()),
            ..SessionArgs::default()
        };
        let finder = fixture_finder(temp.path());
        let now = timestamp("2026-11-20T12:00:00Z");
        let partial = build_session_output_with(&args, &finder, now).unwrap();
        assert!(!partial.coverage_complete);
        assert_eq!(partial.sessions.len(), 1);
        assert_eq!(partial.sessions[0].input_tokens, 3_000);
        assert_eq!(partial.sessions[0].output_tokens, 200);
        assert_eq!(partial.projects.len(), 1);
        assert_eq!(partial.projects[0].totals.total_input_tokens, 3_000);
        assert_eq!(partial.errors.len(), 1);
        assert!(partial.errors[0].contains("2 malformed JSON lines"));
        assert!(partial.sessions[0].total_cost_usd > 0.0);
        assert_eq!(
            serde_json::to_value(&partial).unwrap()["coverageComplete"],
            false
        );
        assert!(render_human(&partial, true).contains("observed subtotals"));
        assert!(render_markdown(&partial).contains("observed subtotals"));

        let lookup = build_session_output_with(
            &SessionArgs {
                provider: Some("claude".into()),
                id: Some("recoverable".into()),
                ..SessionArgs::default()
            },
            &finder,
            now,
        )
        .unwrap();
        assert_eq!(lookup.sessions[0].input_tokens, 3_000);
        assert!(!lookup.coverage_complete);
        assert!(!lookup.sessions[0].model_breakdown.is_empty());

        fs::write(path, format!("{first}\n{second}\n")).unwrap();
        let repaired = build_session_output_with(&args, &finder, now).unwrap();
        assert!(repaired.coverage_complete);
        assert_eq!(repaired.errors, Vec::<String>::new());
        assert_eq!(
            repaired.sessions[0].total_cost_usd,
            partial.sessions[0].total_cost_usd
        );
    }

    #[test]
    fn failed_session_discovery_cannot_report_complete_empty_usage() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("projects"), "not a directory").unwrap();
        let finder = fixture_finder(temp.path());
        let now = timestamp("2026-11-20T12:00:00Z");
        let mut args = SessionArgs {
            provider: Some("claude".into()),
            list: true,
            limit: 10,
            ..SessionArgs::default()
        };
        let output = build_session_output_with(&args, &finder, now).unwrap();
        assert!(!output.coverage_complete);
        assert!(output.sessions.is_empty());
        assert_eq!(output.errors.len(), 1);
        assert!(output.errors[0].contains("Cannot inspect"));
        assert!(render_human(&output, true).contains("Partial source coverage"));
        assert!(render_markdown(&output).contains("Partial source coverage"));

        args.list = false;
        args.id = Some("hidden-session".into());
        let error = build_session_output_with(&args, &finder, now).unwrap_err();
        assert!(error.to_string().contains("source coverage is incomplete"));
        assert!(error.to_string().contains("Cannot inspect"));
    }

    #[test]
    fn diagnostic_session_scan_never_substitutes_a_log_storage_directory_for_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&claude_record(
            "without-cwd",
            "response",
            Some("2026-11-20T10:00:00Z"),
            1_000,
        ))
        .unwrap();
        record.as_object_mut().unwrap().remove("cwd");
        write_claude_log(temp.path(), "session.jsonl", &[record.to_string()]);
        let output = build_session_output_with(
            &SessionArgs {
                provider: Some("claude".into()),
                list: true,
                limit: 10,
                ..SessionArgs::default()
            },
            &fixture_finder(temp.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!(output.coverage_complete);
        assert!(!output.project_attribution_complete);
        assert!(output.sessions[0].project_path.is_none());
        assert_eq!(output.sessions[0].project_attribution, "unknown");
    }

    #[test]
    fn later_project_metadata_cannot_attribute_older_unknown_responses() {
        let temp = tempfile::tempdir().unwrap();
        let mut archive: serde_json::Value = serde_json::from_str(&claude_record(
            "shared-session",
            "old-response",
            Some("2026-11-20T09:00:00Z"),
            1_000,
        ))
        .unwrap();
        archive.as_object_mut().unwrap().remove("cwd");
        write_claude_log(temp.path(), "a-archive.jsonl", &[archive.to_string()]);
        write_claude_log(
            temp.path(),
            "z-live.jsonl",
            &[claude_record(
                "shared-session",
                "new-response",
                Some("2026-11-20T10:00:00Z"),
                2_000,
            )],
        );
        let output = build_session_output_with(
            &SessionArgs {
                provider: Some("claude".into()),
                by_project: true,
                ..SessionArgs::default()
            },
            &fixture_finder(temp.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!(output.coverage_complete);
        assert_eq!(output.sessions.len(), 1);
        assert!(output.sessions[0].project_path.is_none());
        assert_eq!(output.sessions[0].project_attribution, "partial");
        assert!(!output.project_attribution_complete);
        assert_eq!(output.projects.len(), 2);
        assert_eq!(
            output.projects[0].project_path.as_deref(),
            Some("/work/project")
        );
        assert_eq!(output.projects[0].totals.total_input_tokens, 2_000);
        assert_eq!(output.projects[1].attribution, "unknown");
        assert_eq!(output.projects[1].totals.total_input_tokens, 1_000);
        assert!(
            output
                .projects
                .iter()
                .all(|project| !project.coverage_complete)
        );
        assert!(render_human(&output, true).contains("≥$"));
        assert!(render_markdown(&output).contains("≥$"));
    }

    #[test]
    fn exact_session_identity_is_resolved_before_period_filtering() {
        let temp = tempfile::tempdir().unwrap();
        write_claude_log(
            temp.path(),
            "exact.jsonl",
            &[claude_record(
                "abc",
                "exact-old-response",
                Some("2026-11-19T12:00:00Z"),
                1000,
            )],
        );
        write_claude_log(
            temp.path(),
            "partial.jsonl",
            &[claude_record(
                "abc-extended",
                "partial-recent-response",
                Some("2026-11-20T06:00:00Z"),
                2000,
            )],
        );
        let args = SessionArgs {
            provider: Some("claude".to_string()),
            id: Some("abc".to_string()),
            since: Some("2026-11-20T00:00:00Z".to_string()),
            ..SessionArgs::default()
        };

        let error = build_session_output_with(
            &args,
            &fixture_finder(temp.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("No session matches ID 'abc' in the selected period")
        );
    }

    #[test]
    fn partial_session_identity_remains_ambiguous_across_date_filters() {
        let temp = tempfile::tempdir().unwrap();
        write_claude_log(
            temp.path(),
            "old.jsonl",
            &[claude_record(
                "shared-old",
                "old-response",
                Some("2026-11-19T12:00:00Z"),
                1000,
            )],
        );
        write_claude_log(
            temp.path(),
            "recent.jsonl",
            &[claude_record(
                "shared-recent",
                "recent-response",
                Some("2026-11-20T06:00:00Z"),
                2000,
            )],
        );
        let args = SessionArgs {
            provider: Some("claude".to_string()),
            id: Some("shared".to_string()),
            since: Some("2026-11-20T00:00:00Z".to_string()),
            ..SessionArgs::default()
        };

        let error = build_session_output_with(
            &args,
            &fixture_finder(temp.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Session ID 'shared' matches multiple sessions")
        );
    }

    #[test]
    fn response_time_filter_deduplicates_before_applying_boundaries() {
        let temp = tempfile::TempDir::new().unwrap();
        let records = vec![
            claude_record("resumed", "old", Some("2026-11-20T09:59:00Z"), 1_000),
            claude_record("resumed", "start", Some("2026-11-20T10:00:00Z"), 2_000),
            claude_record("resumed", "middle", Some("2026-11-20T10:30:00Z"), 3_000),
            claude_record("resumed", "end", Some("2026-11-20T11:00:00Z"), 4_000),
            claude_record("resumed", "undated", None, 5_000),
        ];
        write_claude_log(temp.path(), "active.jsonl", &records);
        let mut replay = records;
        replay[0] = claude_record("resumed", "old", Some("2026-11-20T10:15:00Z"), 1_000);
        write_claude_log(temp.path(), "replay.jsonl", &replay);
        let args = SessionArgs {
            provider: Some("claude".to_string()),
            since: Some("2026-11-20T10:00:00Z".to_string()),
            until: Some("2026-11-20T11:00:00Z".to_string()),
            by_project: true,
            ..SessionArgs::default()
        };
        let output = build_session_output_with(
            &args,
            &fixture_finder(temp.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert_eq!(output.sessions.len(), 1);
        let session = &output.sessions[0];
        assert_eq!(session.input_tokens, 5_000);
        assert_eq!(session.output_tokens, 200);
        assert_eq!(session.cache_read_tokens, 200);
        assert_eq!(session.duration_minutes, Some(30));
        assert_eq!(session.started_at, Some(timestamp("2026-11-20T10:00:00Z")));
        assert_eq!(session.ended_at, Some(timestamp("2026-11-20T10:30:00Z")));
        assert!((session.total_cost_usd - 0.018_06).abs() < 1e-12);
        assert_eq!(output.projects.len(), 1);
        assert_eq!(output.projects[0].totals.total_cache_read_tokens, 200);
        assert_eq!(output.errors.len(), 1);
        assert!(output.errors[0].contains("omitted 1 response"));
    }

    #[test]
    fn historical_id_and_list_ignore_file_mtime_but_default_filters_event_time() {
        let temp = tempfile::TempDir::new().unwrap();
        write_claude_log(
            temp.path(),
            "old.jsonl",
            &[
                claude_record("ancient-session", "a", Some("2020-01-01T10:00:00Z"), 100),
                claude_record("ancient-session", "b", Some("2020-01-01T11:00:00Z"), 200),
            ],
        );
        let path = temp.path().join("projects/project/old.jsonl");
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        let finder = fixture_finder(temp.path());
        let now = timestamp("2026-11-20T12:00:00Z");
        let mut args = SessionArgs {
            provider: Some("claude".to_string()),
            ..SessionArgs::default()
        };
        let output = build_session_output_with(&args, &finder, now).unwrap();
        assert!(output.sessions.is_empty());
        args.id = Some("ancient".to_string());
        let output = build_session_output_with(&args, &finder, now).unwrap();
        assert_eq!(output.sessions[0].input_tokens, 300);
        assert_eq!(output.sessions[0].duration_minutes, Some(60));
        assert!(!output.period.is_bounded());
        args.id = None;
        args.list = true;
        args.limit = 10;
        assert_eq!(
            build_session_output_with(&args, &finder, now)
                .unwrap()
                .sessions
                .len(),
            1
        );
    }

    #[test]
    fn codex_period_preserves_prior_counter_baselines_without_billing_them_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let fixture = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");
        for directory in ["sessions", "archived_sessions"] {
            let path = temp.path().join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("rollout.jsonl"), fixture).unwrap();
        }
        let args = SessionArgs {
            provider: Some("codex".to_string()),
            since: Some("2026-11-20T00:00:00Z".to_string()),
            until: Some("2026-11-21T00:00:00Z".to_string()),
            ..SessionArgs::default()
        };
        let output = build_session_output_with(
            &args,
            &fixture_finder(temp.path()),
            timestamp("2026-11-25T12:00:00Z"),
        )
        .unwrap();
        assert_eq!(output.sessions.len(), 2);
        let totals = output.totals.unwrap();
        assert_eq!(totals.total_input_tokens, 1_300);
        assert_eq!(totals.total_output_tokens, 350);
        assert_eq!(totals.total_cache_read_tokens, 500);
        assert!((totals.total_cost_usd - 0.002_675).abs() < 1e-12);
        let resumed = output
            .sessions
            .iter()
            .find(|session| session.session_id == "session-a")
            .unwrap();
        assert_eq!(resumed.input_tokens, 600);
        assert_eq!(resumed.models_used, vec!["gpt-4o-mini"]);
        assert_eq!(resumed.started_at, Some(timestamp("2026-11-20T10:01:00Z")));
    }

    #[test]
    fn today_uses_local_midnight_and_excludes_old_touched_transcripts() {
        let temp = tempfile::TempDir::new().unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let start = local_midnight(date).unwrap();
        let before = (start - Duration::seconds(1)).to_rfc3339();
        let at_start = start.to_rfc3339();
        let later = (start + Duration::hours(1)).to_rfc3339();
        write_claude_log(
            temp.path(),
            "resumed.jsonl",
            &[
                claude_record("resumed", "before", Some(&before), 1_000),
                claude_record("resumed", "at-start", Some(&at_start), 2_000),
                claude_record("resumed", "later", Some(&later), 3_000),
            ],
        );
        write_claude_log(
            temp.path(),
            "copied-old.jsonl",
            &[claude_record(
                "old-only",
                "old",
                Some("2020-01-01T10:00:00Z"),
                100_000,
            )],
        );
        let args = SessionArgs {
            today: true,
            provider: Some("claude".to_string()),
            ..SessionArgs::default()
        };
        let output = build_session_output_with(
            &args,
            &fixture_finder(temp.path()),
            start + Duration::hours(12),
        )
        .unwrap();
        assert_eq!(output.sessions.len(), 1);
        assert_eq!(output.sessions[0].input_tokens, 5_000);
        assert_eq!(output.period.start_inclusive, Some(start));
        assert_eq!(output.errors, [] as [String; 0]);
    }

    #[test]
    fn dates_validate_and_date_only_until_includes_the_entire_local_day() {
        let now = timestamp("2026-11-25T12:00:00Z");
        let mut args = SessionArgs {
            since: Some("2026-11-20".to_string()),
            until: Some("2026-11-20".to_string()),
            ..SessionArgs::default()
        };
        let period = SessionPeriod::from_args(&args, now).unwrap();
        assert_eq!(
            period.start_inclusive,
            Some(local_midnight(NaiveDate::from_ymd_opt(2026, 11, 20).unwrap()).unwrap())
        );
        assert_eq!(
            period.end_exclusive,
            Some(local_midnight(NaiveDate::from_ymd_opt(2026, 11, 21).unwrap()).unwrap())
        );
        args.until = Some("2026-11-19".to_string());
        assert!(SessionPeriod::from_args(&args, now).is_err());
        args.until = Some("invalid".to_string());
        assert!(SessionPeriod::from_args(&args, now).is_err());
        args.until = Some("2026-11-20".to_string());
        args.today = true;
        assert!(SessionPeriod::from_args(&args, now).is_err());
        assert_eq!(
            parse_boundary("2026-11-20T10:00:00-05:00", false).unwrap(),
            timestamp("2026-11-20T15:00:00Z")
        );
    }

    #[test]
    fn partial_id_must_be_unique_and_exact_ids_take_precedence() {
        let temp = tempfile::TempDir::new().unwrap();
        write_claude_log(
            temp.path(),
            "sessions.jsonl",
            &[
                claude_record("abc", "first", Some("2020-01-01T10:00:00Z"), 100),
                claude_record("abcd", "second", Some("2020-01-02T10:00:00Z"), 200),
            ],
        );
        let finder = fixture_finder(temp.path());
        let now = timestamp("2026-11-20T12:00:00Z");
        let mut args = SessionArgs {
            id: Some("ab".to_string()),
            provider: Some("claude".to_string()),
            ..SessionArgs::default()
        };
        assert!(
            build_session_output_with(&args, &finder, now)
                .unwrap_err()
                .to_string()
                .contains("multiple sessions")
        );
        args.id = Some("abc".to_string());
        let output = build_session_output_with(&args, &finder, now).unwrap();
        assert_eq!(output.sessions.len(), 1);
        assert_eq!(output.sessions[0].session_id, "abc");
        args.id = Some("missing".to_string());
        assert!(build_session_output_with(&args, &finder, now).is_err());
    }

    #[test]
    fn projects_combine_providers_keep_unknown_projects_and_sort_by_cost() {
        let mut expensive = SessionSummary::from_usage(
            &make_test_usage(),
            Provider::Claude,
            &SessionCostCalculator::new(),
            false,
        );
        expensive.total_cost_usd = 3.0;
        let mut same_project = expensive.clone();
        same_project.provider = "codex".to_string();
        same_project.session_id = "second".to_string();
        same_project.total_cost_usd = 2.0;
        let mut unknown = expensive.clone();
        unknown.project_path = None;
        unknown.total_cost_usd = 1.0;
        let project = ResponseProject::Known("/work/project".into());
        let projects = aggregate_projects(
            &[
                (ResponseProject::Unknown, unknown),
                (project.clone(), same_project),
                (project, expensive),
            ],
            false,
        );
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].providers, vec!["claude", "codex"]);
        assert_eq!(projects[0].totals.session_count, 2);
        assert!((projects[0].totals.total_cost_usd - 5.0).abs() < 1e-12);
        assert_eq!(projects[0].totals.total_cache_read_tokens, 20_000);
        assert_eq!(projects[0].totals.total_cache_creation_tokens, 10_000);
        assert!(projects[1].project_path.is_none());
    }

    fn project_history_finder(root: &Path, now: DateTime<Utc>) -> SessionLogFinder {
        let claude = root.join("claude");
        let codex = root.join("codex");
        let project_dir = claude.join("projects/repo");
        fs::create_dir_all(&project_dir).unwrap();
        let archive = codex.join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        for (id, days, tokens) in [("recent", 2, 1_000), ("old", 60, 8_000)] {
            let entry = json!({
                "type": "assistant", "sessionId": id, "cwd": "/work/repo",
                "timestamp": now - Duration::days(days),
                "message": {"id": id, "model": "claude-sonnet-4-6", "usage": {
                    "input_tokens": tokens, "output_tokens": 0, "cache_read_input_tokens": 20
                }}
            });
            let path = project_dir.join(format!("{id}.jsonl"));
            fs::write(&path, entry.to_string()).unwrap();
            if id == "old" {
                fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified((now - Duration::days(days)).into())
                    .unwrap();
            }
        }
        // A captured report time is an exclusive upper bound. These events
        // precede it, while their freshly copied files have unrelated mtimes.
        let recorded = now - Duration::seconds(1);
        let response = |cwd, model, input, output| {
            json!({
                "cwd": cwd, "timestamp": recorded, "model": model,
                "usage": {"input_tokens": input, "output_tokens": output}
            })
        };
        let known = response(Some("/work/repo"), "gpt-4o", 100, 50);
        let mixed = response(Some("/work/repo"), "unpriced-test-model", 0, 100_000);
        fs::write(archive.join("codex.jsonl"), format!("{known}\n{mixed}")).unwrap();
        fs::write(
            archive.join("unknown-project.jsonl"),
            response(None, "gpt-4o", 1, 0).to_string(),
        )
        .unwrap();
        SessionLogFinder::with_paths(claude, codex)
    }

    #[test]
    fn project_and_id_queries_use_activity_instead_of_archive_mtime() {
        let root = tempfile::tempdir().unwrap();
        let now = local_midnight(NaiveDate::from_ymd_opt(2026, 11, 25).unwrap()).unwrap()
            + Duration::hours(12);
        let finder = project_history_finder(root.path(), now);
        let mut args = SessionArgs {
            by_project: true,
            ..SessionArgs::default()
        };
        let report = build_session_output_with(&args, &finder, now).unwrap();
        let projects = &report.projects;
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].project_path.as_deref(), Some("/work/repo"));
        assert_eq!(projects[0].totals.session_count, 2);
        assert_eq!(projects[0].totals.total_input_tokens, 1_100);
        assert_eq!(projects[0].totals.total_cache_read_tokens, 20);
        // Unknown-model output uses the $15/M fallback rate; known responses
        // in the same session contribute only to the total, not this portion.
        assert!((projects[0].totals.fallback_cost_usd - 1.5).abs() < 1e-9);
        assert!(projects[0].totals.total_cost_usd > projects[0].totals.fallback_cost_usd);
        assert!((report.totals.as_ref().unwrap().fallback_cost_usd - 1.5).abs() < 1e-9);
        assert!(render_human(&report, true).contains("includes fallback pricing"));
        assert!(render_markdown(&report).contains("includes fallback pricing"));
        assert_eq!(projects[0].providers, vec!["claude", "codex"]);
        assert_eq!(projects[1].project_path, None);
        assert_eq!(report.totals.as_ref().unwrap().session_count, 3);
        assert!(render_markdown(&report).contains("| /work/repo | claude, codex | 2 |"));
        assert!(render_human(&report, true).contains("/work/repo"));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["projects"][0]["totalOutputTokens"],
            100_050
        );

        args.by_project = false;
        args.id = Some("old".to_string());
        let archived = build_session_output_with(&args, &finder, now).unwrap();
        assert_eq!(archived.sessions.len(), 1);
        assert_eq!(archived.sessions[0].input_tokens, 8_000);
        args.since = Some((now - Duration::days(7)).to_rfc3339());
        assert!(
            build_session_output_with(&args, &finder, now)
                .unwrap_err()
                .to_string()
                .contains("No session matches")
        );
        args.id = None;
        args.since = None;
        args.today = true;
        assert_eq!(
            build_session_output_with(&args, &finder, now)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }

    #[test]
    fn detailed_session_attributes_recorded_and_fallback_costs_to_each_model() {
        let root = tempfile::tempdir().unwrap();
        let now = timestamp("2026-11-25T12:00:00Z");
        let finder = project_history_finder(root.path(), now);
        let args = SessionArgs {
            provider: Some("codex".to_string()),
            id: Some("codex".to_string()),
            ..SessionArgs::default()
        };
        let report = build_session_output_with(&args, &finder, now).unwrap();
        let row = &report.sessions[0];
        let known = &row.model_breakdown["gpt-4o"];
        let unknown = &row.model_breakdown["unpriced-test-model"];
        assert_eq!(known.responses, 1);
        assert_eq!((known.input_tokens, known.output_tokens), (100, 50));
        assert!((known.total_cost_usd - 0.00075).abs() < 1e-9);
        assert!(known.fallback_cost_usd.abs() < 1e-9);
        assert!((unknown.fallback_cost_usd - 1.5).abs() < 1e-9);
        assert!((row.total_cost_usd - known.total_cost_usd - unknown.total_cost_usd).abs() < 1e-9);
        assert!(render_markdown(&report).contains("1.5000 (fallback estimate)"));
        assert!(render_human(&report, true).contains("unpriced-test-model: $1.5000"));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["sessions"][0]["model_breakdown"]["unpriced-test-model"]
                ["output_tokens"],
            100_000
        );
    }

    #[test]
    fn model_report_reconciles_multi_session_costs_without_assigning_a_primary_model() {
        let root = tempfile::tempdir().unwrap();
        let now = timestamp("2026-11-25T12:00:00Z");
        let finder = project_history_finder(root.path(), now);
        let args = SessionArgs {
            by_model: true,
            ..SessionArgs::default()
        };
        let report = build_session_output_with(&args, &finder, now).unwrap();
        assert!(report.coverage_complete);
        assert_eq!(
            report.period.start_inclusive,
            Some(now - Duration::days(30))
        );
        assert_eq!(report.sessions.len(), 3);
        assert_eq!(report.models.len(), 3);
        let most_expensive = &report.models[0];
        assert_eq!(most_expensive.model, "unpriced-test-model");
        assert_eq!(most_expensive.provider, "codex");
        assert_eq!(most_expensive.session_count, 1);
        assert_eq!(most_expensive.response_count, 1);
        assert_eq!(most_expensive.output_tokens, 100_000);
        assert!((most_expensive.fallback_cost_usd - 1.5).abs() < 1e-9);
        let gpt = report.models.iter().find(|m| m.model == "gpt-4o").unwrap();
        assert_eq!(gpt.session_count, 2);
        assert_eq!(gpt.response_count, 2);
        assert_eq!((gpt.input_tokens, gpt.output_tokens), (101, 50));
        assert!((gpt.total_cost_usd - 0.000_752_5).abs() < 1e-9);
        assert!(gpt.fallback_cost_usd.abs() < 1e-9);
        let totals = report.totals.as_ref().unwrap();
        assert_eq!(totals.session_count, 3);
        assert_eq!(
            report.models.iter().map(|m| m.session_count).sum::<usize>(),
            4
        );
        assert_eq!(
            report.models.iter().map(|m| m.input_tokens).sum::<i64>(),
            totals.total_input_tokens
        );
        assert_eq!(
            report.models.iter().map(|m| m.output_tokens).sum::<i64>(),
            totals.total_output_tokens
        );
        assert_eq!(
            report
                .models
                .iter()
                .map(|m| m.cache_read_tokens)
                .sum::<i64>(),
            totals.total_cache_read_tokens
        );
        let model_cost: f64 = report.models.iter().map(|m| m.total_cost_usd).sum();
        let fallback_cost: f64 = report.models.iter().map(|m| m.fallback_cost_usd).sum();
        assert!((model_cost - totals.total_cost_usd).abs() < 1e-9);
        assert!((fallback_cost - totals.fallback_cost_usd).abs() < 1e-9);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["models"][0]["responseCount"], 1);
        assert_eq!(json["models"][0]["outputTokens"], 100_000);
        assert!(render_human(&report, true).contains("Usage by Model"));
        assert!(render_markdown(&report).contains("| codex | gpt-4o | 2 | 2 | 101 | 50 |"));
        assert!(render_markdown(&report).contains("includes fallback pricing"));
        assert!(!render_markdown(&report).contains("| Provider | Session |"));
    }

    #[test]
    fn model_report_deduplicates_before_period_filtering_and_retains_partial_coverage() {
        let root = tempfile::tempdir().unwrap();
        let records = vec![
            claude_record("first", "old", Some("2026-11-20T09:59:00Z"), 100_000),
            claude_record("first", "included", Some("2026-11-20T10:00:00Z"), 1_000),
            claude_record("second", "later", Some("2026-11-20T10:30:00Z"), 2_000),
            claude_record("second", "end", Some("2026-11-20T11:00:00Z"), 100_000),
            claude_record("second", "undated", None, 100_000),
        ];
        write_claude_log(root.path(), "active.jsonl", &records);
        let mut replay = records;
        replay[0] = claude_record("first", "old", Some("2026-11-20T10:15:00Z"), 100_000);
        replay.push("malformed response".into());
        write_claude_log(root.path(), "replay.jsonl", &replay);
        let report = build_session_output_with(
            &SessionArgs {
                by_model: true,
                provider: Some("claude".into()),
                since: Some("2026-11-20T10:00:00Z".into()),
                until: Some("2026-11-20T11:00:00Z".into()),
                ..SessionArgs::default()
            },
            &fixture_finder(root.path()),
            timestamp("2026-11-20T12:00:00Z"),
        )
        .unwrap();
        assert!(!report.coverage_complete);
        assert_eq!(report.models.len(), 1);
        let model = &report.models[0];
        assert_eq!(model.session_count, 2);
        assert_eq!(model.response_count, 2);
        assert_eq!(model.input_tokens, 3_000);
        assert_eq!(model.output_tokens, 200);
        assert_eq!(model.cache_read_tokens, 200);
        assert!(report.errors.iter().any(|e| e.contains("malformed JSON")));
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("omitted 1 response"))
        );
        assert!(render_human(&report, true).contains("observed subtotals"));
        assert!(render_markdown(&report).contains("observed subtotals"));
    }

    #[test]
    fn model_report_keeps_provider_namespaces_and_codex_counter_baselines_separate() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("sessions");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("rollout.jsonl"),
            include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl"),
        )
        .unwrap();
        let mut claude: serde_json::Value = serde_json::from_str(&claude_record(
            "custom-model-session",
            "claude-response",
            Some("2026-11-20T10:30:00Z"),
            100,
        ))
        .unwrap();
        claude["message"]["model"] = json!("gpt-4o-mini");
        write_claude_log(root.path(), "custom.jsonl", &[claude.to_string()]);
        let report = build_session_output_with(
            &SessionArgs {
                by_model: true,
                since: Some("2026-11-20T00:00:00Z".into()),
                until: Some("2026-11-21T00:00:00Z".into()),
                ..SessionArgs::default()
            },
            &fixture_finder(root.path()),
            timestamp("2026-11-25T12:00:00Z"),
        )
        .unwrap();
        assert!(report.coverage_complete);
        let same_model: Vec<_> = report
            .models
            .iter()
            .filter(|m| m.model == "gpt-4o-mini")
            .collect();
        assert_eq!(same_model.len(), 2);
        assert_eq!(
            same_model
                .iter()
                .map(|m| m.provider.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["claude", "codex"])
        );
        assert_eq!(
            report
                .models
                .iter()
                .filter(|m| m.provider == "codex")
                .map(|m| m.input_tokens)
                .sum::<i64>(),
            1_300
        );
        assert_eq!(
            report
                .models
                .iter()
                .filter(|m| m.provider == "codex")
                .map(|m| m.cache_read_tokens)
                .sum::<i64>(),
            500
        );
    }

    #[test]
    fn model_selection_rejects_conflicting_modes_and_escapes_untrusted_names() {
        use clap::Parser;
        for flag in ["--list", "--by-project", "--id"] {
            let mut argv = vec!["session", "--by-model", flag];
            if flag == "--id" {
                argv.push("session-id");
            }
            assert!(SessionArgs::try_parse_from(argv).is_err());
        }
        let args = SessionArgs {
            by_model: true,
            by_project: true,
            ..SessionArgs::default()
        };
        assert!(validate_session_selection(&args).is_err());
        let models = vec![ModelSummary {
            provider: "claude".into(),
            model: "custom|model\n\x1b[31m".into(),
            ..ModelSummary::default()
        }];
        let mut human = String::new();
        render_human_models(&mut human, &models);
        assert!(!human.contains('\x1b'));
        let mut markdown = String::new();
        render_markdown_model_summary(&mut markdown, &models);
        assert!(markdown.contains("custom\\|model\\n"));
        assert!(!markdown.contains('\x1b'));
    }

    #[test]
    fn hour_activity_deduplicates_before_date_filtering_and_uses_response_hours() {
        let root = tempfile::tempdir().unwrap();
        let records = vec![
            claude_record("first", "before", Some("2026-11-20T09:59:59Z"), 90_000),
            claude_record("first", "start", Some("2026-11-20T10:00:00Z"), 1_000),
            claude_record("first", "next-day", Some("2026-11-21T10:15:00Z"), 2_000),
            claude_record("first", "offset", Some("2026-11-20T06:30:00-05:00"), 3_000),
            claude_record("second", "same-hour", Some("2026-11-20T10:40:00Z"), 4_000),
            claude_record("second", "end", Some("2026-11-22T00:00:00Z"), 80_000),
            claude_record("second", "undated", None, 100_000),
        ];
        write_claude_log(root.path(), "active.jsonl", &records);
        let mut replay = records;
        replay[0] = claude_record("first", "before", Some("2026-11-20T10:05:00Z"), 90_000);
        replay.push("malformed response".into());
        write_claude_log(root.path(), "replay.jsonl", &replay);
        let report = build_session_output_with(
            &SessionArgs {
                by_time: Some(SessionTimeGrouping::Hour),
                provider: Some("claude".into()),
                since: Some("2026-11-20T10:00:00Z".into()),
                until: Some("2026-11-22T00:00:00Z".into()),
                ..SessionArgs::default()
            },
            &fixture_finder(root.path()),
            timestamp("2026-11-25T12:00:00Z"),
        )
        .unwrap();
        assert!(!report.coverage_complete);
        let activity = report.activity.as_ref().unwrap();
        assert_eq!(activity.undated_response_count, 1);
        assert_eq!(activity.timezone, "UTC");
        assert_eq!(activity.buckets.len(), 2);
        let ten = &activity.buckets[0];
        assert_eq!((ten.index, ten.label.as_str()), (10, "10:00"));
        assert_eq!((ten.session_count, ten.response_count), (2, 3));
        assert_eq!((ten.input_tokens, ten.output_tokens), (7_000, 300));
        assert_eq!(ten.cache_read_tokens, 300);
        let eleven = &activity.buckets[1];
        assert_eq!(
            (eleven.index, eleven.session_count, eleven.response_count),
            (11, 1, 1)
        );
        assert_eq!(eleven.input_tokens, 3_000);
        let totals = report.totals.as_ref().unwrap();
        assert_eq!(totals.session_count, 2);
        assert_eq!(
            totals.total_input_tokens,
            ten.input_tokens + eleven.input_tokens
        );
        assert!((totals.total_cost_usd - ten.total_cost_usd - eleven.total_cost_usd).abs() < 1e-12);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("malformed JSON"))
        );
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("omitted 1 response"))
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["activity"]["groupBy"], "hour");
        assert_eq!(json["activity"]["buckets"][0]["totalTokens"], 7_600);
        assert_eq!(json["activity"]["buckets"][0]["pricingComplete"], true);
        assert!(render_human(&report, true).contains("Usage by Hour of Day (UTC)"));
        let markdown = render_markdown(&report);
        assert!(markdown.contains("| 10:00 | 2 | 3 | 7000 | 300 | 300 | 0 |"));
        assert!(markdown.contains("observed subtotals"));
        assert!(!markdown.contains("| Provider | Session |"));
    }

    #[test]
    fn weekday_activity_uses_utc_monday_order_and_distinct_sessions_across_weeks() {
        let root = tempfile::tempdir().unwrap();
        write_claude_log(
            root.path(),
            "weekdays.jsonl",
            &[
                claude_record("repeat", "sunday", Some("2026-11-22T23:00:00Z"), 1_000),
                claude_record("repeat", "monday", Some("2026-11-22T23:30:00-02:00"), 2_000),
                claude_record("repeat", "last-week", Some("2026-11-16T11:00:00Z"), 3_000),
            ],
        );
        let now = timestamp("2026-11-25T12:00:00Z");
        let report = build_session_output_with(
            &SessionArgs {
                by_time: Some(SessionTimeGrouping::Weekday),
                provider: Some("claude".into()),
                ..SessionArgs::default()
            },
            &fixture_finder(root.path()),
            now,
        )
        .unwrap();
        assert!(report.coverage_complete);
        assert_eq!(
            report.period.start_inclusive,
            Some(now - Duration::days(30))
        );
        let buckets = &report.activity.as_ref().unwrap().buckets;
        assert_eq!(buckets.len(), 2);
        assert_eq!((buckets[0].index, buckets[0].label.as_str()), (0, "Monday"));
        assert_eq!(
            (buckets[0].session_count, buckets[0].response_count),
            (1, 2)
        );
        assert_eq!(buckets[0].input_tokens, 5_000);
        assert_eq!((buckets[1].index, buckets[1].label.as_str()), (6, "Sunday"));
        assert_eq!(buckets[1].input_tokens, 1_000);
        assert_eq!(report.totals.as_ref().unwrap().session_count, 1);
        assert!(render_human(&report, true).contains("Usage by Weekday (UTC)"));
        assert!(render_markdown(&report).contains("| Monday | 1 | 2 |"));
    }

    fn activity_response(
        at: &str,
        model: &str,
        tokens: crate::core::pricing::ResponseTokens,
    ) -> crate::core::session_logs::SessionResponse {
        crate::core::session_logs::SessionResponse {
            timestamp: Some(timestamp(at)),
            model: model.into(),
            tokens,
            project: ResponseProject::Unknown,
            dedup_key: None,
            dedup_aliases: Vec::new(),
        }
    }

    #[test]
    fn time_activity_preserves_historical_rates_cache_tokens_and_fallback_estimates() {
        use crate::core::pricing::ResponseTokens;

        let mut source = String::new();
        for (date, rate) in [("2026-11-01", 2), ("2026-11-02", 4)] {
            use std::fmt::Write;
            writeln!(source, "[[historical]]\nmodel = 'claude-sonnet-4-6'\neffective_from = '{date}'\n[historical.rates]\ninput_per_million = {rate}\noutput_per_million = {rate}\ncache_read_per_million = {rate}\ncache_creation_per_million = {rate}\ncache_creation_1h_per_million = {rate}").unwrap();
        }
        let calculator =
            SessionCostCalculator::with_pricing(PricingTable::with_overrides(&source).unwrap());
        let usage = SessionUsage {
            session_id: "historical".into(),
            responses: vec![
                activity_response(
                    "2026-11-01T10:00:00Z",
                    "claude-sonnet-4-6",
                    ResponseTokens {
                        input: 1_000_000,
                        ..ResponseTokens::default()
                    },
                ),
                activity_response(
                    "2026-11-02T10:00:00Z",
                    "claude-sonnet-4-6",
                    ResponseTokens {
                        input: 1_000_000,
                        output: 400_000,
                        cache_read: 300_000,
                        cache_write_5m: 100_000,
                        cache_write_1h: 200_000,
                        ..ResponseTokens::default()
                    },
                ),
                activity_response(
                    "2026-11-02T10:30:00Z",
                    "unpriced-test-model",
                    ResponseTokens {
                        output: 100_000,
                        ..ResponseTokens::default()
                    },
                ),
            ],
            ..SessionUsage::default()
        };
        let mut buckets = BTreeMap::new();
        aggregate_time_activity(&usage, SessionTimeGrouping::Hour, &calculator, &mut buckets);
        let bucket = &buckets[&10];
        assert_eq!((bucket.session_count, bucket.response_count), (1, 3));
        assert_eq!(
            (bucket.input_tokens, bucket.output_tokens),
            (2_000_000, 500_000)
        );
        assert_eq!(
            (bucket.cache_read_tokens, bucket.cache_creation_tokens),
            (300_000, 300_000)
        );
        assert_eq!(bucket.total_tokens, 3_100_000);
        assert!((bucket.known_cost_usd - 10.0).abs() < 1e-12);
        assert!((bucket.fallback_cost_usd - 1.5).abs() < 1e-12);
        assert!((bucket.total_cost_usd - 11.5).abs() < 1e-12);
        assert!(!bucket.pricing_complete);
    }

    #[test]
    fn time_activity_without_dates_is_incomplete_with_no_invented_buckets() {
        let root = tempfile::tempdir().unwrap();
        write_claude_log(
            root.path(),
            "undated.jsonl",
            &[claude_record("unknown", "undated", None, 1_000)],
        );
        let report = build_session_output_with(
            &SessionArgs {
                by_time: Some(SessionTimeGrouping::Hour),
                provider: Some("claude".into()),
                ..SessionArgs::default()
            },
            &fixture_finder(root.path()),
            timestamp("2026-11-25T12:00:00Z"),
        )
        .unwrap();
        assert!(!report.coverage_complete);
        assert!(report.sessions.is_empty());
        let activity = report.activity.as_ref().unwrap();
        assert_eq!(activity.undated_response_count, 1);
        assert!(activity.buckets.is_empty());
        for rendered in [render_human(&report, true), render_markdown(&report)] {
            assert!(rendered.contains("No dated responses found"));
            assert!(rendered.contains("observed subtotals"));
            assert!(rendered.contains("omitted 1 response"));
        }
    }

    #[test]
    fn time_activity_rejects_conflicting_modes_and_invalid_groupings() {
        use clap::Parser;

        for flag in ["--id", "--list", "--by-project", "--by-model"] {
            let mut argv = vec!["session", "--by-time", "hour", flag];
            if flag == "--id" {
                argv.push("session-id");
            }
            assert!(SessionArgs::try_parse_from(argv).is_err());
        }
        assert!(SessionArgs::try_parse_from(["session", "--by-time", "month"]).is_err());
        let args = SessionArgs {
            by_time: Some(SessionTimeGrouping::Weekday),
            by_model: true,
            ..SessionArgs::default()
        };
        assert!(validate_session_selection(&args).is_err());
    }

    fn make_test_usage() -> SessionUsage {
        SessionUsage {
            session_id: "test-session-123".to_string(),
            project_path: Some("/home/user/project".into()),
            started_at: Some(Utc::now() - Duration::hours(1)),
            ended_at: Some(Utc::now()),
            input_tokens: 100_000,
            output_tokens: 50_000,
            cache_read_tokens: 10_000,
            cache_creation_tokens: 5_000,
            models_used: {
                let mut set = HashSet::new();
                set.insert("claude-3-opus".to_string());
                set
            },
            message_count: 10,
            responses: Vec::new(),
        }
    }

    #[test]
    fn session_summary_from_usage() {
        let usage = make_test_usage();
        let summary = SessionSummary::from_usage(
            &usage,
            Provider::Claude,
            &SessionCostCalculator::new(),
            false,
        );

        assert_eq!(summary.session_id, "test-session-123");
        assert_eq!(summary.provider, "claude");
        assert_eq!(summary.input_tokens, 100_000);
        assert_eq!(summary.output_tokens, 50_000);
        assert!(summary.total_cost_usd > 0.0);
        assert_eq!(summary.duration_minutes, Some(60));
    }

    #[test]
    fn calculate_totals_aggregates() {
        let usage = make_test_usage();
        let calculator = SessionCostCalculator::new();
        let summary1 = SessionSummary::from_usage(&usage, Provider::Claude, &calculator, false);
        let summary2 = SessionSummary::from_usage(&usage, Provider::Codex, &calculator, false);

        let totals = calculate_totals(&[summary1, summary2]);

        assert_eq!(totals.session_count, 2);
        assert_eq!(totals.total_input_tokens, 200_000);
        assert_eq!(totals.total_output_tokens, 100_000);
        assert!(totals.total_cost_usd > 0.0);
    }

    #[test]
    fn render_human_empty_sessions() {
        let output = SessionOutput {
            schema_version: "caut.v1",
            generated_at: Utc::now(),
            command: "session",
            period: SessionPeriod::default(),
            coverage_complete: true,
            project_attribution_complete: true,
            sessions: vec![],
            projects: vec![],
            models: vec![],
            activity: None,
            totals: None,
            errors: vec![],
        };

        let rendered = render_human(&output, true);
        assert!(rendered.contains("No sessions found"));
    }

    #[test]
    fn render_markdown_format() {
        let mut usage = make_test_usage();
        // The twelfth character crosses the old byte-slice boundary.
        usage.session_id = "12345678901é-archive".to_string();
        let summary = SessionSummary::from_usage(
            &usage,
            Provider::Claude,
            &SessionCostCalculator::new(),
            false,
        );
        let totals = calculate_totals(std::slice::from_ref(&summary));

        let output = SessionOutput {
            schema_version: "caut.v1",
            generated_at: Utc::now(),
            command: "session",
            period: SessionPeriod::default(),
            coverage_complete: true,
            project_attribution_complete: false,
            sessions: vec![summary],
            projects: vec![],
            models: vec![],
            activity: None,
            totals: Some(totals),
            errors: vec![],
        };

        let rendered = render_markdown(&output);
        assert!(rendered.contains("# Session Summary"));
        assert!(rendered.contains("| Provider |"));
        assert!(rendered.contains("| 12345678901é |"));
        assert!(rendered.contains("## Totals"));
    }
}
