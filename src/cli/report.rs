//! Weekly, monthly and custom-period usage reports.

use std::fmt::Write as _;

use chrono::Utc;
use clap::{Args, ValueEnum};

use crate::cli::args::OutputFormat;
use crate::core::provider::Provider;
use crate::core::report::{
    self, CostChange, CountChange, PeriodicReport, ReportPeriod, ReportQuery, ReportTotals,
};
use crate::error::Result;
use crate::render::safe_text;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum CalendarPeriod {
    /// Last completed UTC week, Monday through Sunday
    Week,
    /// Last completed UTC calendar month
    Month,
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// Calendar period to report (default: week); compares the preceding period
    #[arg(long, value_enum, conflicts_with_all = ["since", "until"])]
    pub period: Option<CalendarPeriod>,

    /// Inclusive custom start: UTC YYYY-MM-DD or RFC 3339 timestamp
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// Exclusive timestamp end, or inclusive UTC date (default: now)
    #[arg(long, value_name = "DATE", requires = "since")]
    pub until: Option<String>,

    /// Local providers: claude, codex, gemini, both, all (default: both)
    #[arg(long, short, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Maximum session, model and project rows per period; totals include all rows
    #[arg(long, default_value = "20", value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub limit: u32,
}

/// Build and render one report using the application's resolved output defaults.
///
/// # Errors
/// Returns an error for invalid arguments, pricing/configuration or serialization.
/// Partial source coverage is reported in the result rather than hidden.
pub fn execute(
    args: &ReportArgs,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    let as_of = Utc::now();
    let request = ReportQuery {
        period: args.period.map(|period| match period {
            CalendarPeriod::Week => report::CalendarPeriod::Week,
            CalendarPeriod::Month => report::CalendarPeriod::Month,
        }),
        since: args.since.clone(),
        until: args.until.clone(),
        provider: args.provider.clone(),
        limit: args.limit,
    }
    .resolve(Provider::PRIMARY, as_of)?;
    let output = report::build_output_at(&request, as_of)?;
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                if pretty {
                    serde_json::to_string_pretty(&output)?
                } else {
                    serde_json::to_string(&output)?
                }
            );
        }
        OutputFormat::Human | OutputFormat::Md => {
            for report in &output.data {
                print!("{}", render(report, format == OutputFormat::Md, no_color));
            }
        }
    }
    Ok(())
}

fn count(value: Option<i64>) -> String {
    value.map_or_else(|| "unknown".into(), |value| value.to_string())
}

fn dollars(totals: &ReportTotals) -> String {
    totals.known_cost_usd.map_or_else(
        || "unknown".into(),
        |cost| {
            let partial = if totals.coverage_complete && totals.pricing_complete {
                ""
            } else {
                "≥"
            };
            format!("{partial}${cost:.6}")
        },
    )
}

fn reason(value: Option<&str>) -> &'static str {
    match value {
        Some("unpricedUsage") => "unpriced usage",
        Some("previousZero") => "previous period is zero",
        _ => "incomplete source coverage",
    }
}

fn count_change(change: &CountChange) -> String {
    change.delta.map_or_else(
        || format!("unavailable ({})", reason(change.reason)),
        |delta| {
            change.percent_change.map_or_else(
                || format!("{delta:+} (percentage unavailable)"),
                |percent| format!("{delta:+} ({percent:+.1}%)"),
            )
        },
    )
}

fn cost_change(change: &CostChange) -> String {
    change.delta.map_or_else(
        || format!("unavailable ({})", reason(change.reason)),
        |delta| {
            change.percent_change.map_or_else(
                || format!("{delta:+.6} USD (percentage unavailable)"),
                |percent| format!("{delta:+.6} USD ({percent:+.1}%)"),
            )
        },
    )
}

fn heading(output: &mut String, title: &str, markdown: bool) {
    writeln!(output, "\n{}{title}\n", if markdown { "## " } else { "" }).ok();
}

fn render(report: &PeriodicReport, markdown: bool, no_color: bool) -> String {
    let mut output = String::new();
    let title = match report.period_kind {
        ReportPeriod::Week => "Weekly usage report",
        ReportPeriod::Month => "Monthly usage report",
        ReportPeriod::Custom => "Usage report",
    };
    if !markdown && !no_color {
        writeln!(output, "\x1b[1;36m{title}\x1b[0m\n").ok();
    } else {
        writeln!(output, "{}{title}\n", if markdown { "# " } else { "" }).ok();
    }
    for (label, period) in [
        ("Reported", &report.current.period),
        ("Previous", &report.previous.period),
    ] {
        writeln!(
            output,
            "{label}: {} to {} (end exclusive, UTC)",
            period.start_inclusive.to_rfc3339(),
            period.end_exclusive.to_rfc3339()
        )
        .ok();
    }
    render_summary(&mut output, report, markdown);
    render_providers(&mut output, report, markdown);
    render_breakdowns(&mut output, report, markdown);
    render_projects(&mut output, report, markdown);
    let incomplete: Vec<_> = report
        .coverage
        .iter()
        .filter(|coverage| !coverage.complete)
        .collect();
    if !incomplete.is_empty() {
        heading(&mut output, "Coverage", markdown);
        for source in incomplete {
            for issue in &source.issues {
                writeln!(
                    output,
                    "- {}: {}",
                    source.provider,
                    safe_text(issue, markdown)
                )
                .ok();
            }
            if let Some(usage) = &source.undated_usage {
                writeln!(
                    output,
                    "  Unallocated: {} responses, {} tokens; excluded from both periods.",
                    usage.response_count, usage.total_tokens
                )
                .ok();
            }
        }
    }
    writeln!(output, "\n{}", report.note).ok();
    output
}

fn render_summary(output: &mut String, report: &PeriodicReport, markdown: bool) {
    heading(output, "Summary", markdown);
    let current = &report.current.totals;
    let previous = &report.previous.totals;
    let rows = [
        (
            "Known API cost",
            dollars(current),
            dollars(previous),
            cost_change(&report.comparison.cost_usd),
        ),
        (
            "Tokens",
            count(current.total_tokens),
            count(previous.total_tokens),
            count_change(&report.comparison.total_tokens),
        ),
        (
            "Responses",
            count(current.response_count),
            count(previous.response_count),
            count_change(&report.comparison.responses),
        ),
        (
            "Sessions",
            count(current.session_count),
            count(previous.session_count),
            count_change(&report.comparison.sessions),
        ),
    ];
    if markdown {
        writeln!(
            output,
            "| Metric | Reported | Previous | Change |\n|---|---:|---:|---|"
        )
        .ok();
    }
    for (label, current, previous, change) in rows {
        if markdown {
            writeln!(output, "| {label} | {current} | {previous} | {change} |").ok();
        } else {
            writeln!(
                output,
                "{label:<16} {current:>16}  previous {previous:>16}  {change}"
            )
            .ok();
        }
    }
    for (label, totals) in [("Reported", current), ("Previous", previous)] {
        if totals.unpriced_responses.is_some_and(|count| count > 0) {
            writeln!(output, "\n{label}: {} responses / {} tokens have no applicable price; the dollar amount covers priced responses only.", count(totals.unpriced_responses), count(totals.unpriced_tokens)).ok();
        }
    }
}

fn render_providers(output: &mut String, report: &PeriodicReport, markdown: bool) {
    heading(output, "Providers", markdown);
    if markdown {
        writeln!(output, "| Provider | Tokens | Known API cost | Previous cost | Cost change |\n|---|---:|---:|---:|---|").ok();
    }
    for ((current, previous), comparison) in report
        .current
        .providers
        .iter()
        .zip(&report.previous.providers)
        .zip(&report.provider_comparisons)
    {
        let tokens = count(current.totals.total_tokens);
        let cost = dollars(&current.totals);
        let previous = dollars(&previous.totals);
        let change = cost_change(&comparison.change.cost_usd);
        if markdown {
            writeln!(
                output,
                "| {} | {tokens} | {cost} | {previous} | {change} |",
                current.provider
            )
            .ok();
        } else {
            writeln!(
                output,
                "{}: {tokens} tokens, {cost}; previous {previous}; {change}",
                current.provider
            )
            .ok();
        }
    }
}

fn render_breakdowns(output: &mut String, report: &PeriodicReport, markdown: bool) {
    heading(output, "Models in reported period", markdown);
    if markdown {
        writeln!(
            output,
            "| Provider | Model | Responses | Tokens | Known API cost |\n|---|---|---:|---:|---:|"
        )
        .ok();
    }
    for model in &report.current.models {
        let name = safe_text(&model.model, markdown);
        let responses = count(model.totals.response_count);
        let tokens = count(model.totals.total_tokens);
        let cost = dollars(&model.totals);
        if markdown {
            writeln!(
                output,
                "| {} | {name} | {responses} | {tokens} | {cost} |",
                model.provider
            )
            .ok();
        } else {
            writeln!(
                output,
                "{} / {name}: {responses} responses, {tokens} tokens, {cost}",
                model.provider
            )
            .ok();
        }
    }
    heading(output, "Sessions in reported period", markdown);
    if markdown {
        writeln!(
            output,
            "| Provider | Session | Responses | Tokens | Known API cost |\n|---|---|---:|---:|---:|"
        )
        .ok();
    }
    for session in &report.current.sessions {
        let id = safe_text(&session.session_id, markdown);
        let responses = count(session.totals.response_count);
        let tokens = count(session.totals.total_tokens);
        let cost = dollars(&session.totals);
        if markdown {
            writeln!(
                output,
                "| {} | {id} | {responses} | {tokens} | {cost} |",
                session.provider
            )
            .ok();
        } else {
            writeln!(
                output,
                "{} / {id}: {responses} responses, {tokens} tokens, {cost}",
                session.provider
            )
            .ok();
        }
    }
    if report.current.sessions.is_empty() && report.current.models.is_empty() {
        writeln!(output, "No dated responses were observed in this period.").ok();
    }
    if report.current.omitted_models > 0
        || report.current.omitted_sessions > 0
        || report.current.omitted_projects > 0
    {
        writeln!(
            output,
            "\n{} model rows, {} session rows and {} project rows omitted by --limit; totals include them.",
            report.current.omitted_models, report.current.omitted_sessions,
            report.current.omitted_projects
        )
        .ok();
    }
}

fn render_projects(output: &mut String, report: &PeriodicReport, markdown: bool) {
    heading(output, "Projects in reported period", markdown);
    if !report.current.project_attribution_complete {
        writeln!(output, "Some responses have no known project or contain conflicting project evidence. Named project costs are observed subtotals; provider and period totals still include those responses.\n").ok();
    }
    if markdown {
        writeln!(output, "| Project | Providers | Sessions | Responses | Tokens | Known API cost |\n|---|---|---:|---:|---:|---:|").ok();
    }
    for project in &report.current.projects {
        let unknown = if project.attribution == "ambiguous" {
            "Unknown project (conflicting evidence)"
        } else {
            "Unknown project"
        };
        let name = safe_text(project.project_path.as_deref().unwrap_or(unknown), markdown);
        let providers = project.providers.join(", ");
        let sessions = count(project.totals.session_count);
        let responses = count(project.totals.response_count);
        let tokens = count(project.totals.total_tokens);
        let cost = dollars(&project.totals);
        if markdown {
            writeln!(
                output,
                "| {name} | {providers} | {sessions} | {responses} | {tokens} | {cost} |"
            )
            .ok();
        } else {
            writeln!(output, "{name} ({providers}): {sessions} sessions, {responses} responses, {tokens} tokens, {cost}").ok();
        }
    }
    if report.current.projects.is_empty() {
        writeln!(output, "No project usage was observed in this period.").ok();
    } else {
        writeln!(
            output,
            "\nA session spanning projects counts once in each project row."
        )
        .ok();
    }
}
