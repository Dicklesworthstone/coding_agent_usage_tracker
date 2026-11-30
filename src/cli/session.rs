//! Session cost attribution command.
//!
//! Implements `caut session` to show per-session cost breakdowns from
//! Claude Code and Codex session logs.

use crate::cli::args::{OutputFormat, SessionArgs};
use crate::core::pricing::SessionCostCalculator;
use crate::core::provider::Provider;
use crate::core::session_logs::{
    ClaudeSessionParser, CodexSessionParser, SessionLogFinder, SessionLogPath, SessionUsage,
    merge_session_usages,
};
use crate::error::{CautError, Result};
use chrono::{DateTime, Duration, Local, Utc};
use serde::Serialize;
use std::collections::BTreeMap;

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
    pub primary_model: String,
    pub confidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
}

impl SessionSummary {
    fn from_usage(usage: &SessionUsage, provider: Provider, calc: &SessionCostCalculator) -> Self {
        let cost = calc.calculate(usage);

        let duration_minutes = match (usage.started_at, usage.ended_at) {
            (Some(start), Some(end)) => Some((end - start).num_minutes()),
            _ => None,
        };

        let mut models: Vec<String> = usage.models_used.iter().cloned().collect();
        models.sort();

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
            primary_model: cost.model,
            confidence: cost.confidence.description().to_string(),
            project_path: usage.project_path.as_ref().map(|p| p.display().to_string()),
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
    pub sessions: Vec<SessionSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<ProjectSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<SessionTotals>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Estimated cost of all matching sessions attributed to a working directory.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    pub project_path: Option<String>,
    #[serde(flatten)]
    pub totals: SessionTotals,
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

/// Build session output data without rendering.
///
/// This is the shared data-building logic used by both `execute` (the CLI
/// command) and `serve` (the background daemon).
///
/// # Errors
/// Returns an error if session log discovery fails or log parsing fails
/// for all sessions.
pub fn build_session_output(args: &SessionArgs) -> Result<SessionOutput> {
    collect_sessions(args, &SessionLogFinder::new()?, Utc::now())
}

fn collect_sessions(
    args: &SessionArgs,
    finder: &SessionLogFinder,
    now: DateTime<Utc>,
) -> Result<SessionOutput> {
    let today = now.with_timezone(&Local).date_naive();
    let since_date = args.since.or_else(|| {
        if args.today {
            Some(today)
        } else if args.by_project && args.id.is_none() {
            Some(today - Duration::days(29))
        } else {
            None
        }
    });
    let recent_since =
        (since_date.is_none() && args.id.is_none()).then(|| now - Duration::hours(24));

    // Determine which providers to query
    let providers = match &args.provider {
        Some(name) => match Provider::from_cli_name(name)? {
            provider @ (Provider::Claude | Provider::Codex) => vec![provider],
            _ => {
                return Err(CautError::Config(format!(
                    "No local session logs for {name}"
                )));
            }
        },
        None => vec![Provider::Claude, Provider::Codex],
    };

    let mut sessions = Vec::new();
    let mut errors = Vec::new();
    let calculator = SessionCostCalculator::new();

    // Collect sessions from each provider
    for provider in providers {
        let logs = finder.find_sessions(provider, recent_since, None);

        let mut usages = Vec::new();
        for log in logs {
            match parse_log(&log) {
                Ok(log_sessions) => usages.extend(log_sessions),
                Err(e) => errors.push(format!("{}: {}", log.path.display(), e)),
            }
        }
        for usage in merge_session_usages(usages) {
            if let Some(ref id) = args.id
                && !usage.session_id.contains(id)
            {
                continue;
            }
            // Restoring an archive changes file mtime without changing recorded activity.
            if let Some(end) = usage.ended_at {
                if end > now
                    || recent_since.is_some_and(|start| end < start)
                    || since_date
                        .is_some_and(|start| end.with_timezone(&Local).date_naive() < start)
                {
                    continue;
                }
            } else if since_date.is_some() || recent_since.is_some() {
                continue;
            }
            sessions.push(SessionSummary::from_usage(&usage, provider, &calculator));
        }
    }

    // Sort by end time (most recent first)
    sessions.sort_by_key(|b| std::cmp::Reverse(b.ended_at));

    // Apply limit for list mode
    if args.list && sessions.len() > args.limit {
        sessions.truncate(args.limit);
    }

    // Calculate totals if showing multiple sessions
    let totals = if sessions.len() > 1 || args.list || args.today || args.by_project {
        Some(calculate_totals(&sessions))
    } else {
        None
    };

    let projects = args
        .by_project
        .then(|| group_projects(std::mem::take(&mut sessions)));

    Ok(SessionOutput {
        schema_version: "caut.v1",
        generated_at: now,
        command: "session",
        sessions,
        projects,
        totals,
        errors,
    })
}

fn group_projects(sessions: Vec<SessionSummary>) -> Vec<ProjectSummary> {
    let mut groups = BTreeMap::<Option<String>, Vec<SessionSummary>>::new();
    for session in sessions {
        groups
            .entry(session.project_path.clone())
            .or_default()
            .push(session);
    }
    let mut projects: Vec<_> = groups
        .into_iter()
        .map(|(project_path, members)| ProjectSummary {
            project_path,
            totals: calculate_totals(&members),
        })
        .collect();
    // Equal-cost groups retain deterministic path order.
    projects.sort_by(|a, b| b.totals.total_cost_usd.total_cmp(&a.totals.total_cost_usd));
    projects
}

/// Execute the session command.
///
/// # Errors
/// Returns an error if session log discovery fails, log parsing fails for all
/// sessions, or output serialization fails.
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

/// Parse a session log file.
fn parse_log(log: &SessionLogPath) -> Result<Vec<SessionUsage>> {
    match log.provider {
        Provider::Claude => ClaudeSessionParser.parse_sessions(&log.path),
        Provider::Codex => CodexSessionParser.parse_sessions(&log.path),
        _ => Err(CautError::Config(format!(
            "Session logs not supported for provider: {}",
            log.provider.cli_name()
        ))),
    }
}

/// Calculate aggregate totals.
fn calculate_totals(sessions: &[SessionSummary]) -> SessionTotals {
    let total_cost_usd: f64 = sessions.iter().map(|s| s.total_cost_usd).sum();
    let total_input_tokens: i64 = sessions.iter().map(|s| s.input_tokens).sum();
    let total_output_tokens: i64 = sessions.iter().map(|s| s.output_tokens).sum();
    let total_duration_minutes: i64 = sessions.iter().filter_map(|s| s.duration_minutes).sum();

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
        total_cache_read_tokens: sessions.iter().map(|s| s.cache_read_tokens).sum(),
        total_cache_creation_tokens: sessions.iter().map(|s| s.cache_creation_tokens).sum(),
        total_duration_minutes,
        cost_per_hour_usd,
    }
}

/// Render human-readable output.
fn render_human(output: &SessionOutput, no_color: bool) -> String {
    use std::fmt::Write;
    let mut buf = String::new();

    if let Some(projects) = &output.projects {
        return render_projects(projects, output, false);
    }

    if output.sessions.is_empty() {
        writeln!(buf, "No sessions found in the specified time range.").ok();
        writeln!(buf, "\nTip: Use --today to show all sessions from today,").ok();
        writeln!(buf, "     or --list to show recent sessions.").ok();
        return buf;
    }

    // Header
    let title = if output.sessions.len() == 1 {
        "Session Summary"
    } else {
        "Session Summaries"
    };

    if no_color {
        writeln!(buf, "=== {title} ===\n").ok();
    } else {
        writeln!(buf, "\x1b[1;36m=== {title} ===\x1b[0m\n").ok();
    }

    // Individual sessions
    for session in &output.sessions {
        render_session(&mut buf, session, no_color);
        writeln!(buf).ok();
    }

    // Totals if available
    if let Some(ref totals) = output.totals {
        render_totals(&mut buf, totals, no_color);
    }

    // Errors
    if !output.errors.is_empty() {
        writeln!(buf, "\nWarnings:").ok();
        for err in &output.errors {
            writeln!(buf, "  - {err}").ok();
        }
    }

    buf
}

fn render_projects(projects: &[ProjectSummary], output: &SessionOutput, markdown: bool) -> String {
    use std::fmt::Write;
    let mut buf = String::new();
    if markdown {
        writeln!(buf, "# Session costs by project\n").ok();
        writeln!(
            buf,
            "| Project | Sessions | Duration (min) | Estimated cost |"
        )
        .ok();
        writeln!(buf, "| --- | ---: | ---: | ---: |").ok();
    } else {
        writeln!(buf, "Session costs by project").ok();
    }
    for project in projects {
        let path = project
            .project_path
            .as_deref()
            .unwrap_or("(unknown project)");
        let totals = &project.totals;
        let qualifier = if totals.fallback_cost_usd > 0.0 {
            " (includes fallback pricing)"
        } else {
            ""
        };
        let path = path.replace(['\n', '\r'], " ");
        if markdown {
            writeln!(
                buf,
                "| {} | {} | {} | ${:.2}{qualifier} |",
                path.replace('|', "\\|"),
                totals.session_count,
                totals.total_duration_minutes,
                totals.total_cost_usd
            )
            .ok();
        } else {
            writeln!(
                buf,
                "${:.2}{qualifier}  {} sessions  {} min  {}",
                totals.total_cost_usd, totals.session_count, totals.total_duration_minutes, path
            )
            .ok();
        }
    }
    if projects.is_empty() {
        writeln!(buf, "\nNo sessions found in the specified time range.").ok();
    }
    if let Some(totals) = &output.totals {
        writeln!(
            buf,
            "\nTotal: ${:.2} across {} sessions",
            totals.total_cost_usd, totals.session_count
        )
        .ok();
    }
    for warning in &output.errors {
        writeln!(buf, "\nWarning: {warning}").ok();
    }
    buf
}

fn render_session(buf: &mut String, session: &SessionSummary, no_color: bool) {
    use std::fmt::Write;

    let provider_display = match session.provider.as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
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
            local_start.format("%H:%M"),
            local_end.format("%H:%M")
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
    let total_tokens = session.input_tokens + session.output_tokens;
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

    // Model
    writeln!(buf, "  Model: {}", session.primary_model).ok();

    // Project if available
    if let Some(ref project) = session.project_path {
        // Show just the project name, not full path
        let project_name = std::path::Path::new(project)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(project);
        writeln!(buf, "  Project: {project_name}").ok();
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

    let total_tokens = totals.total_input_tokens + totals.total_output_tokens;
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
    if let Some(projects) = &output.projects {
        return render_projects(projects, output, true);
    }
    let mut buf = String::new();

    writeln!(buf, "# Session Summary\n").ok();
    writeln!(
        buf,
        "Generated: {}\n",
        output.generated_at.format("%Y-%m-%d %H:%M:%S UTC")
    )
    .ok();

    if output.sessions.is_empty() {
        writeln!(buf, "No sessions found.\n").ok();
        return buf;
    }

    // Sessions table
    writeln!(
        buf,
        "| Provider | Session | Duration | Cost | Tokens | Model |"
    )
    .ok();
    writeln!(
        buf,
        "|----------|---------|----------|------|--------|-------|"
    )
    .ok();

    for session in &output.sessions {
        let duration = session
            .duration_minutes
            .map_or_else(|| "-".to_string(), |m| format!("{m}m"));
        let tokens = format!("{}K", (session.input_tokens + session.output_tokens) / 1000);

        writeln!(
            buf,
            "| {} | {} | {} | ${:.2} | {} | {} |",
            session.provider,
            session.session_id.chars().take(12).collect::<String>(),
            duration,
            session.total_cost_usd,
            tokens,
            session.primary_model
        )
        .ok();
    }

    // Totals
    if let Some(ref totals) = output.totals {
        writeln!(buf, "\n## Totals\n").ok();
        writeln!(buf, "- **Sessions**: {}", totals.session_count).ok();
        writeln!(buf, "- **Total Cost**: ${:.2}", totals.total_cost_usd).ok();
        #[allow(clippy::cast_precision_loss)] // token counts fit in f64
        let total_tokens_k =
            (totals.total_input_tokens + totals.total_output_tokens) as f64 / 1000.0;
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

    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
        let summary =
            SessionSummary::from_usage(&usage, Provider::Claude, &SessionCostCalculator::new());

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
        let summary1 =
            SessionSummary::from_usage(&usage, Provider::Claude, &SessionCostCalculator::new());
        let summary2 =
            SessionSummary::from_usage(&usage, Provider::Codex, &SessionCostCalculator::new());

        let totals = calculate_totals(&[summary1, summary2]);

        assert_eq!(totals.session_count, 2);
        assert_eq!(totals.total_input_tokens, 200_000);
        assert_eq!(totals.total_output_tokens, 100_000);
        assert!(totals.total_cost_usd > 0.0);
    }

    #[test]
    fn project_and_id_queries_use_activity_instead_of_archive_mtime() {
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let claude = root.path().join("claude");
        let codex = root.path().join("codex");
        let project_dir = claude.join("projects/repo");
        fs::create_dir_all(&project_dir).unwrap();
        let archive = codex.join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let now = Utc::now();
        for (id, days, tokens) in [("recent", 2, 1_000), ("old", 60, 8_000)] {
            let entry = serde_json::json!({
                "type": "assistant", "sessionId": id, "cwd": "/work/repo",
                "timestamp": now - Duration::days(days),
                "message": {"id": id, "model": "claude-sonnet-4-6", "usage": {
                    "input_tokens": tokens, "cache_read_input_tokens": 20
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
        let response = |cwd, model, input, output| {
            serde_json::json!({
                "cwd": cwd, "timestamp": now, "model": model,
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
        let finder = SessionLogFinder::with_paths(claude, codex);
        let mut args = SessionArgs {
            by_project: true,
            ..SessionArgs::default()
        };
        let report = collect_sessions(&args, &finder, now).unwrap();
        let projects = report.projects.as_ref().unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].project_path.as_deref(), Some("/work/repo"));
        assert_eq!(projects[0].totals.session_count, 2);
        assert_eq!(projects[0].totals.total_input_tokens, 1_100);
        assert_eq!(projects[0].totals.total_cache_read_tokens, 20);
        // 100k output tokens at the $15/M fallback rate. Known-model responses in
        // this same session contribute to the total but not the fallback portion.
        assert!((projects[0].totals.fallback_cost_usd - 1.5).abs() < 1e-9);
        assert!(projects[0].totals.total_cost_usd > projects[0].totals.fallback_cost_usd);
        assert!((report.totals.as_ref().unwrap().fallback_cost_usd - 1.5).abs() < 1e-9);
        assert!(render_human(&report, true).contains("includes fallback pricing"));
        assert!(render_markdown(&report).contains("includes fallback pricing"));
        assert_eq!(projects[1].project_path, None);
        assert_eq!(report.totals.as_ref().unwrap().session_count, 3);
        assert!(render_markdown(&report).contains("| /work/repo | 2 |"));
        assert!(render_human(&report, true).contains("/work/repo"));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["projects"][0]["totalOutputTokens"],
            100_050
        );

        args.by_project = false;
        args.id = Some("old".to_string());
        let archived = collect_sessions(&args, &finder, now).unwrap();
        assert_eq!(archived.sessions.len(), 1);
        assert_eq!(archived.sessions[0].input_tokens, 8_000);
        args.since = Some((now - Duration::days(7)).date_naive());
        assert!(
            collect_sessions(&args, &finder, now)
                .unwrap()
                .sessions
                .is_empty()
        );
        args.id = None;
        args.since = None;
        args.today = true;
        assert_eq!(
            collect_sessions(&args, &finder, now)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }

    #[test]
    fn render_human_empty_sessions() {
        let output = SessionOutput {
            schema_version: "caut.v1",
            generated_at: Utc::now(),
            command: "session",
            sessions: vec![],
            projects: None,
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
        let summary =
            SessionSummary::from_usage(&usage, Provider::Claude, &SessionCostCalculator::new());
        let totals = calculate_totals(std::slice::from_ref(&summary));

        let output = SessionOutput {
            schema_version: "caut.v1",
            generated_at: Utc::now(),
            command: "session",
            sessions: vec![summary],
            projects: None,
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
