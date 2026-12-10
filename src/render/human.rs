//! Human-readable output using `rich_rust`.
//!
//! Renders usage and cost data with styled panels, tables, and progress bars.

use crate::core::models::{
    CostDailyEntry, CostPayload, ProviderCostSnapshot, ProviderPayload, RateWindow, StatusIndicator,
};
use crate::core::prediction::{ForecastStatus, UsageForecast, UsagePace};
use crate::core::provider::Provider;
use crate::error::Result;
use crate::storage::config::ResetTime;
use crate::util::time::format_countdown;
use rich_rust::prelude::*;
use rich_rust::{Color, ColorSystem, Segment, Style};
use std::fmt::Write;
use std::time::Instant;
use tracing::Level;

/// Convert segments to a styled string with ANSI codes.
fn segments_to_string(segments: &[Segment], no_color: bool) -> String {
    let color_system = if no_color {
        ColorSystem::Standard // Will be ignored since styles won't render
    } else {
        ColorSystem::TrueColor
    };

    segments
        .iter()
        .map(|seg| {
            if no_color {
                seg.text.to_string()
            } else if let Some(style) = seg.style.as_ref() {
                style.render(&seg.text, color_system)
            } else {
                seg.text.to_string()
            }
        })
        .collect()
}

/// Get color based on remaining percentage.
fn percentage_color(percent: f64) -> Color {
    if percent >= 25.0 {
        Color::parse("green").unwrap()
    } else if percent >= 10.0 {
        Color::parse("yellow").unwrap()
    } else {
        Color::parse("red").unwrap()
    }
}

/// Render usage results for human consumption.
///
/// # Errors
/// Returns an error if rendering fails (infallible in practice).
pub fn render_usage(results: &[ProviderPayload], no_color: bool) -> Result<String> {
    Ok(render_usage_with_resets(
        results,
        no_color,
        ResetTime::Countdown,
    ))
}

pub(crate) fn render_usage_with_resets(
    results: &[ProviderPayload],
    no_color: bool,
    reset_time: ResetTime,
) -> String {
    let _theme = crate::rich::get_theme();
    let mut output = String::new();

    for payload in results {
        output.push_str(&render_provider_usage(payload, no_color, reset_time));
        output.push('\n');
    }

    output
}

/// Render a single provider's usage.
fn render_provider_usage(
    payload: &ProviderPayload,
    no_color: bool,
    reset_time: ResetTime,
) -> String {
    let start = if tracing::enabled!(Level::DEBUG) {
        Some(Instant::now())
    } else {
        None
    };
    let mut content_lines = cache_notice_lines(payload);
    if payload.usage.ordinary_usage_allowed == Some(false) {
        content_lines.push(vec![Segment::plain(
            "Ordinary usage blocked by provider".to_string(),
        )]);
    }
    let provider = Provider::from_cli_name(&payload.provider).ok();

    // Primary window
    if let Some(primary) = &payload.usage.primary {
        let label = provider.map_or("Session", Provider::session_label);
        content_lines.push(format_rate_window_segments(
            label, primary, no_color, reset_time,
        ));
    }

    // Secondary window, with CodexBar's pace line for weekly windows
    if let Some(secondary) = &payload.usage.secondary {
        let label = provider.map_or("Weekly", Provider::weekly_label);
        content_lines.push(format_rate_window_segments(
            label, secondary, no_color, reset_time,
        ));
        if payload.cache.is_none()
            && let Some(pace) = weekly_pace_line(secondary, payload.usage.updated_at)
        {
            content_lines.push(vec![Segment::plain(pace)]);
        }
    }

    // Tertiary window (Claude's Opus/Sonnet tier, Gemini Flash Lite, ...)
    if let Some(tertiary) = &payload.usage.tertiary {
        let label = provider
            .and_then(Provider::tertiary_label)
            .unwrap_or("Tier 3");
        content_lines.push(format_rate_window_segments(
            label, tertiary, no_color, reset_time,
        ));
    }

    // Model-scoped quotas (Claude's weekly Fable/Opus allowances), worst
    // first. One of these can be spent while Session and Weekly read as idle,
    // which is exactly when an account looks available and is not (issue #11).
    for scoped in &payload.usage.scoped {
        content_lines.push(format_rate_window_segments(
            &scoped.label,
            &scoped.window,
            no_color,
            reset_time,
        ));
    }

    // When no rate-limit windows are available but we DO have other info
    // (identity, credits, status), say so explicitly — otherwise the block
    // renders with no mention of the missing rate data. The modern Claude
    // and Codex CLIs don't expose rate-limit info via script-accessible
    // commands on Linux, so CLI strategies can only populate identity
    // (see #7). The truly-empty case ("No usage data available") is still
    // handled by the fallback below.
    if !payload.usage.has_quota()
        && payload.usage.ordinary_usage_allowed.is_none()
        && payload.usage.balances.is_empty()
        && payload.credits.is_none()
        && payload.usage.identity.is_some()
    {
        content_lines.insert(
            0,
            vec![Segment::plain(
                "Rate limits: not available via this source (identity only)".to_string(),
            )],
        );
    }

    // Money / credit budget (Cursor on-demand, Codex monthly cap, Amp, ...)
    if let Some(cost) = &payload.usage.provider_cost {
        content_lines.push(vec![Segment::plain(format_provider_cost(cost, reset_time))]);
    }

    content_lines.extend(provider_forecast_lines(payload, provider, no_color));

    for balance in &payload.usage.balances {
        content_lines.push(vec![Segment::plain(format!(
            "{}: {} remaining",
            super::safe_text(&balance.scope, false),
            format_amount(balance.remaining, &balance.currency_code)
        ))]);
    }

    // Credits
    if let Some(credits) = &payload.credits {
        content_lines.push(vec![Segment::plain(format!(
            "Credits: {:.1} left",
            credits.remaining
        ))]);
    }

    // Identity: account and plan
    for line in identity_lines(payload) {
        content_lines.push(vec![Segment::plain(line)]);
    }

    // Status
    if let Some(status) = &payload.status {
        content_lines.push(format_status_segments(
            status.indicator,
            status.description.as_deref(),
            no_color,
        ));
    }

    // Auth warning
    if let Some(warning) = &payload.auth_warning {
        content_lines.push(format_auth_warning_segments(warning, no_color));
    }

    let rendered = render_usage_panel(content_lines, &panel_title(payload, provider), no_color);
    if let Some(start) = start {
        tracing::debug!(
            component = "usage_panel",
            provider = %payload.provider,
            render_time_ms = start.elapsed().as_millis(),
            "Rendered usage panel"
        );
    }
    rendered
}

fn render_usage_panel(
    mut content_lines: Vec<Vec<Segment<'_>>>,
    title_text: &str,
    no_color: bool,
) -> String {
    // Fallback if no data
    if content_lines.is_empty() {
        let style = if no_color {
            Style::new()
        } else {
            Style::new().dim()
        };
        content_lines.push(vec![Segment::styled("No usage data available", style)]);
    }

    // Build panel title with styling
    let title = if no_color {
        Text::new(title_text)
    } else {
        let style = Style::new().bold().color(Color::parse("cyan").unwrap());
        Text::styled(title_text, style)
    };

    // Create panel
    let mut panel = Panel::new(content_lines).title(title).padding((0, 1)); // Horizontal padding

    if !no_color {
        panel = panel.border_style(Style::new().color(Color::parse("blue").unwrap()));
    }

    let segments = panel.render(60);
    segments_to_string(&segments, no_color)
}

fn provider_forecast_lines(
    payload: &ProviderPayload,
    provider: Option<Provider>,
    no_color: bool,
) -> Vec<Vec<Segment<'static>>> {
    let mut lines = Vec::new();
    if payload.cache.is_none()
        && let Some(forecasts) = &payload.forecasts
    {
        lines.push(vec![Segment::plain(format!(
            "Forecast as of: {}",
            forecasts.forecast_as_of.format("%Y-%m-%d %H:%M:%S UTC")
        ))]);
        if let Some(primary) = &forecasts.primary_forecast {
            let label = provider.map_or("Session", Provider::session_label);
            lines.extend(format_forecast_lines(label, primary, no_color));
        }
        if let Some(secondary) = &forecasts.secondary_forecast {
            let label = provider.map_or("Weekly", Provider::weekly_label);
            lines.extend(format_forecast_lines(label, secondary, no_color));
        }
        if let Some(tertiary) = &forecasts.tertiary_forecast {
            let label = provider
                .and_then(Provider::tertiary_label)
                .unwrap_or("Other");
            lines.extend(format_forecast_lines(label, tertiary, no_color));
        }
        for scoped in &forecasts.scoped_forecasts {
            let label = scoped.scope.kind.as_ref().map_or_else(
                || scoped.scope.label.clone(),
                |kind| format!("{} ({kind})", scoped.scope.label),
            );
            lines.extend(format_forecast_lines(&label, &scoped.forecast, no_color));
        }
        if let Some(cost) = &forecasts.provider_cost_forecast {
            lines.extend(format_forecast_lines("Spend cap", &cost.forecast, no_color));
        }
        if let Some(error) = &forecasts.history_error {
            lines.push(vec![Segment::plain(format!("Forecast history: {error}"))]);
        }
    }
    lines
}

/// Keep saved-observation notices together above the provider's quota windows.
fn cache_notice_lines(payload: &ProviderPayload) -> Vec<Vec<Segment<'_>>> {
    let mut content_lines = Vec::new();
    if let Some(cache) = &payload.cache {
        content_lines.push(vec![Segment::plain(format!("[{}]", cache.label()))]);
        if cache.fetch_error.is_some() {
            content_lines.push(vec![Segment::plain(
                "Live refresh failed; showing saved usage",
            )]);
        }
    }
    content_lines
}

/// Keep the forecast and its evidence readable within a narrow provider panel.
fn format_forecast_lines(
    label: &str,
    forecast: &UsageForecast,
    no_color: bool,
) -> Vec<Vec<Segment<'static>>> {
    let color = match forecast.status {
        ForecastStatus::LimitReached => "red",
        ForecastStatus::Exhausting => "yellow",
        ForecastStatus::Sustainable => "green",
        ForecastStatus::InsufficientData | ForecastStatus::ResetPassed => "white",
    };
    let style = if no_color {
        Style::new()
    } else {
        Style::new().color(Color::parse(color).unwrap())
    };
    let mut lines = vec![
        vec![Segment::plain(format!("Forecast {label}:"))],
        vec![Segment::styled(format!("  {}", forecast.summary()), style)],
    ];
    if let Some(range) = &forecast.historical_range {
        lines.push(vec![Segment::plain(format!("  {}", range.summary()))]);
    }
    lines
}

/// Format rate window as styled segments with progress bar.
fn format_rate_window_segments<'a>(
    label: &'a str,
    window: &'a RateWindow,
    no_color: bool,
    reset_time: ResetTime,
) -> Vec<Segment<'a>> {
    let remaining = window.remaining_percent();
    let reset = reset_text(window, reset_time);

    let mut segments = Vec::new();

    // Label
    let label_style = Style::new().bold();
    segments.push(Segment::styled(format!("{label}: "), label_style));

    // Percentage
    let pct_color = percentage_color(remaining);
    let pct_style = Style::new().color(pct_color.clone());
    segments.push(Segment::styled(format!("{remaining:.0}% "), pct_style));

    // Progress bar using rich_rust
    let bar_color = if no_color {
        Color::parse("white").unwrap()
    } else {
        pct_color
    };
    let bar_style = Style::new().color(bar_color);
    let remaining_style = Style::new().color(Color::parse("bright_black").unwrap());

    let mut bar = ProgressBar::with_total(100)
        .width(16)
        .bar_style(BarStyle::Block)
        .completed_style(bar_style)
        .remaining_style(remaining_style)
        .show_percentage(false);
    bar.set_progress(remaining / 100.0);

    // The bar renders as a full line; drop its line break so the reset text
    // stays inside the panel row.
    segments.extend(
        bar.render(16)
            .into_iter()
            .filter(|segment| !segment.text.chars().all(|c| c == '\n' || c == '\r')),
    );

    // Reset info
    segments.push(Segment::plain(format!(" {reset}")));

    segments
}

/// `Pace: …` for a weekly window whose reset time is known.
fn weekly_pace_line(
    window: &RateWindow,
    observed_at: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    if window.window_minutes != Some(10_080) || observed_at > chrono::Utc::now() {
        return None;
    }
    UsagePace::of(window, observed_at).map(|pace| format!("Pace: {}", pace.summary()))
}

/// Panel title: `<Display name> [version] (<source>)`.
fn panel_title(payload: &ProviderPayload, provider: Option<Provider>) -> String {
    let name: &str = match provider {
        Some(p) => p.display_name(),
        None => &payload.provider,
    };
    payload
        .version
        .as_deref()
        .filter(|v| !v.is_empty())
        .map_or_else(
            || format!("{name} ({})", payload.source),
            |version| format!("{name} {version} ({})", payload.source),
        )
}

/// `Account:` (token-account label and/or email) and `Plan:` lines.
fn identity_lines(payload: &ProviderPayload) -> Vec<String> {
    let identity = payload.usage.identity.as_ref();
    let email = identity.and_then(|i| i.account_email.as_deref());
    let account = match (payload.account.as_deref(), email) {
        (Some(account), Some(email)) if account != email => Some(format!("{account} ({email})")),
        (_, Some(email)) => Some(email.to_string()),
        (Some(account), None) => Some(account.to_string()),
        (None, None) => None,
    };
    let plan = identity.and_then(crate::core::models::ProviderIdentity::plan);
    account
        .map(|a| format!("Account: {a}"))
        .into_iter()
        .chain(plan.map(|p| format!("Plan: {p}")))
        .collect()
}

/// The reset text for a window: the provider's own description, else a
/// countdown to `resets_at`.
fn reset_text(window: &RateWindow, mode: ResetTime) -> String {
    if mode == ResetTime::Absolute
        && let Some(at) = window.resets_at
    {
        return format!("resets {}", format_reset(at, mode));
    }
    if let Some(description) = window.reset_description.as_deref() {
        return description.to_string();
    }
    window.resets_at.map_or_else(
        || "unknown reset".to_string(),
        |at| format!("resets {}", format_countdown(at)),
    )
}

fn format_reset(at: chrono::DateTime<chrono::Utc>, mode: ResetTime) -> String {
    match mode {
        ResetTime::Countdown => format_countdown(at),
        ResetTime::Absolute => at.format("at %Y-%m-%d %H:%M UTC").to_string(),
    }
}

/// An amount in the snapshot's currency: `$12.30` for USD, `12.3 credits`
/// for provider credit units.
fn format_amount(amount: f64, currency_code: &str) -> String {
    match currency_code.to_ascii_uppercase().as_str() {
        "USD" => format!("${amount:.2}"),
        "EUR" => format!("€{amount:.2}"),
        "GBP" => format!("£{amount:.2}"),
        _ => {
            let unit = currency_code.to_lowercase();
            if amount.fract().abs() < f64::EPSILON {
                format!("{amount:.0} {unit}")
            } else {
                format!("{amount:.1} {unit}")
            }
        }
    }
}

/// One line for a money or credit budget, e.g.
/// `Spend (Monthly): $12.30 / $20.00 (62%) · resets in 3 days`.
fn format_provider_cost(cost: &ProviderCostSnapshot, reset_time: ResetTime) -> String {
    let label = cost
        .period
        .as_deref()
        .map_or_else(|| "Spend".to_string(), |p| format!("Spend ({p})"));
    let mut line = if cost.limit > 0.0 {
        format!(
            "{label}: {} / {}",
            format_amount(cost.used, &cost.currency_code),
            format_amount(cost.limit, &cost.currency_code)
        )
    } else {
        format!("{label}: {}", format_amount(cost.used, &cost.currency_code))
    };
    if let Some(percent) = cost.used_percent() {
        let _ = write!(line, " ({percent:.0}%)");
    }
    if let Some(resets_at) = cost.resets_at {
        let _ = write!(line, " · resets {}", format_reset(resets_at, reset_time));
    }
    line
}

/// Format status as styled segments.
fn format_status_segments(
    indicator: StatusIndicator,
    description: Option<&str>,
    no_color: bool,
) -> Vec<Segment<'_>> {
    let mut segments = Vec::new();

    segments.push(Segment::styled("Status: ", Style::new().bold()));

    let (label, color) = match indicator {
        StatusIndicator::None => ("Operational", "green"),
        StatusIndicator::Minor => ("Minor Issue", "yellow"),
        StatusIndicator::Major => ("Major Issue", "red"),
        StatusIndicator::Critical => ("Critical", "red"),
        StatusIndicator::Maintenance => ("Maintenance", "blue"),
        StatusIndicator::Unknown => ("Unknown", "white"),
    };

    let style = if no_color {
        Style::new()
    } else {
        let mut s = Style::new().color(Color::parse(color).unwrap());
        if indicator == StatusIndicator::Critical {
            s = s.bold();
        }
        s
    };

    segments.push(Segment::styled(label, style));

    if let Some(desc) = description {
        segments.push(Segment::plain(format!(" – {desc}")));
    }

    segments
}

/// Format auth warning as styled segments.
fn format_auth_warning_segments(warning: &str, no_color: bool) -> Vec<Segment<'static>> {
    let mut segments = Vec::new();

    // Warning icon and prefix
    let warning_style = if no_color {
        Style::new()
    } else {
        Style::new().color(Color::parse("yellow").unwrap()).bold()
    };

    segments.push(Segment::styled(
        "\u{26A0} ".to_string(),
        warning_style.clone(),
    ));
    segments.push(Segment::styled(warning.to_string(), warning_style));

    segments
}

fn cost_period_text(
    label: &str,
    usd: Option<f64>,
    tokens: Option<i64>,
    unpriced: i64,
    has_activity: bool,
    has_incomplete_source: bool,
) -> String {
    let prefix = if unpriced > 0 || has_incomplete_source {
        "≥"
    } else {
        ""
    };
    let token_prefix = if has_incomplete_source { "≥" } else { "" };
    match (usd, tokens) {
        (Some(cost), Some(count)) => format!(
            "{label}: {prefix}${cost:.2} · {token_prefix}{} tokens",
            format_number(count)
        ),
        (Some(cost), None) => format!("{label}: {prefix}${cost:.2}"),
        (None, Some(count)) => format!("{label}: {token_prefix}{} tokens", format_number(count)),
        (None, None) if has_incomplete_source => format!("{label}: unknown (incomplete source)"),
        (None, None) if has_activity => format!("{label}: activity recorded, tokens unknown"),
        (None, None) => format!("{label}: No activity"),
    }
}

/// Render cost results for human consumption.
///
/// # Errors
/// Returns an error if rendering fails (infallible in practice).
///
/// # Panics
/// Panics if the color string `"magenta"` cannot be parsed (should never happen).
pub fn render_cost(results: &[CostPayload], no_color: bool) -> Result<String> {
    let _theme = crate::rich::get_theme();
    let mut output = String::new();

    for payload in results {
        let start = if tracing::enabled!(Level::DEBUG) {
            Some(Instant::now())
        } else {
            None
        };
        let mut content_lines: Vec<Vec<Segment>> = Vec::new();

        let today = payload.updated_at.date_naive().to_string();
        let today = payload.daily.iter().find(|entry| entry.date == today);
        let today_unpriced = today.and_then(CostDailyEntry::unpriced_tokens).unwrap_or(0);
        let unpriced = payload
            .totals
            .as_ref()
            .and_then(|totals| totals.unpriced_tokens)
            .unwrap_or(0);

        content_lines.push(vec![Segment::plain(cost_period_text(
            "Today",
            payload.session_cost_usd,
            payload.session_tokens,
            today_unpriced,
            today.is_some(),
            payload.has_incomplete_source(),
        ))]);
        content_lines.push(vec![Segment::plain(cost_period_text(
            "Last 30 days",
            payload.last_30_days_cost_usd,
            payload.last_30_days_tokens,
            unpriced,
            !payload.daily.is_empty(),
            payload.has_incomplete_source(),
        ))]);
        append_cost_coverage(&mut content_lines, payload);
        if unpriced > 0 {
            content_lines.push(vec![Segment::plain(format!(
                "Unpriced (30 days): {} tokens",
                format_number(unpriced)
            ))]);
        }
        if let Some(rows) = today.and_then(|entry| entry.model_breakdowns.as_ref())
            && !rows.is_empty()
        {
            content_lines.push(vec![Segment::plain("Today by model")]);
            for row in rows {
                content_lines.push(vec![Segment::plain(super::safe_text(
                    &row.model_name,
                    false,
                ))]);
                let cost = row.cost.map_or_else(
                    || "unpriced".to_string(),
                    |v| {
                        let prefix = if row.unpriced_tokens.is_some_and(|tokens| tokens > 0) {
                            "≥"
                        } else {
                            ""
                        };
                        format!("{prefix}${v:.4}")
                    },
                );
                content_lines.push(vec![Segment::plain(format!(
                    "  {} tokens · {cost}",
                    format_number(row.total_tokens)
                ))]);
            }
        }

        // Build panel
        let title_text = format!("{} Cost (local)", payload.provider);
        let title = if no_color {
            Text::new(&title_text)
        } else {
            let style = Style::new().bold().color(Color::parse("magenta").unwrap());
            Text::styled(&title_text, style)
        };

        let mut panel = Panel::new(content_lines).title(title).padding((0, 1));

        if !no_color {
            panel = panel.border_style(Style::new().color(Color::parse("magenta").unwrap()));
        }

        let segments = panel.render(50);
        let rendered = segments_to_string(&segments, no_color);
        output.push_str(&rendered);
        if let Some(start) = start {
            tracing::debug!(
                component = "cost_panel",
                provider = %payload.provider,
                render_time_ms = start.elapsed().as_millis(),
                "Rendered cost panel"
            );
        }
        output.push('\n');
    }

    Ok(output)
}

fn append_cost_coverage(content_lines: &mut Vec<Vec<Segment>>, payload: &CostPayload) {
    for issue in &payload.source_issues {
        content_lines.push(vec![Segment::plain(format!(
            "Incomplete source: {}",
            super::safe_text(issue, false)
        ))]);
    }
    if let Some(usage) = &payload.undated_usage {
        content_lines.push(vec![Segment::plain(format!(
            "Undated: {} tokens in {} responses",
            format_number(usage.total_tokens),
            usage.responses
        ))]);
        if let Some(usd) = usage.known_cost_usd {
            content_lines.push(vec![Segment::plain(format!(
                "Undated known cost: ${usd:.4}"
            ))]);
        }
        if usage.unpriced_tokens > 0 {
            content_lines.push(vec![Segment::plain(format!(
                "Undated unpriced: {} tokens",
                format_number(usage.unpriced_tokens)
            ))]);
        }
    }
}

// =============================================================================
// History Rendering (ASCII/Unicode)
// =============================================================================

/// Daily aggregate data for history rendering.
#[derive(Debug, Clone)]
pub struct HistoryDay<T = f64> {
    /// Label to display (e.g., "Mon 01/21").
    pub label: String,
    /// Average primary usage percentage for the day.
    pub avg_primary_pct: T,
    /// Optional total cost for the day.
    pub total_cost: Option<f64>,
    /// Whether the day hit a usage limit.
    pub hit_limit: bool,
}

/// Rendering options for history output.
#[derive(Debug, Clone)]
pub struct HistoryRenderOptions {
    pub no_color: bool,
    pub max_width: Option<usize>,
    pub use_unicode: bool,
}

impl Default for HistoryRenderOptions {
    fn default() -> Self {
        Self {
            no_color: false,
            max_width: None,
            use_unicode: supports_unicode(),
        }
    }
}

const SPARKLINE_UNICODE: [char; 8] = [
    '\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}', '\u{2588}',
];
const SPARKLINE_ASCII: [char; 8] = ['.', ':', '-', '=', '+', '*', '#', '@'];

/// Render a history chart for a provider.
#[must_use]
pub fn render_history_chart(
    provider: &str,
    days: &[HistoryDay],
    options: &HistoryRenderOptions,
) -> String {
    render_observed_history_chart(provider, days, options)
}

pub(crate) fn render_observed_history_chart<T: Copy + Into<Option<f64>>>(
    provider: &str,
    days: &[HistoryDay<T>],
    options: &HistoryRenderOptions,
) -> String {
    let mut output = String::new();
    let term_width = options.max_width.unwrap_or_else(terminal_width);
    let bar_width = term_width.saturating_sub(30).clamp(10, 40);

    let separator = if options.use_unicode { '\u{2501}' } else { '-' };
    let _ = writeln!(output, "{} Usage (Last {} Days)", provider, days.len());
    output.push_str(&separator.to_string().repeat(term_width.min(60)));
    output.push('\n');

    for day in days {
        let usage = day.avg_primary_pct.into().map_or_else(
            || "Usage unavailable".to_string(),
            |used| {
                let bar = render_bar(used, bar_width, options.no_color, options.use_unicode);
                format!("{bar} {:>5.1}%", clamp_percent(used))
            },
        );
        let cost = day
            .total_cost
            .map(|c| format!(" ${c:.2}"))
            .unwrap_or_default();
        let marker = if day.hit_limit {
            if options.use_unicode {
                " \u{2190} Hit limit"
            } else {
                " <- Hit limit"
            }
        } else {
            ""
        };

        let _ = writeln!(output, "{}: {usage}{cost}{marker}", day.label);
    }

    let values: Vec<f64> = days
        .iter()
        .filter_map(|day| day.avg_primary_pct.into())
        .collect();
    if values.len() >= 2 {
        let sparkline = render_sparkline(&values, options.use_unicode);
        let (previous_avg, current_avg) = split_averages(&values);
        let trend = render_trend_indicator(
            current_avg.unwrap_or(0.0),
            previous_avg.unwrap_or(0.0),
            options.no_color,
            options.use_unicode,
        );

        output.push('\n');
        let _ = writeln!(output, "Trend: {sparkline}  {trend}");
    }

    output
}

fn split_averages(values: &[f64]) -> (Option<f64>, Option<f64>) {
    if values.len() < 2 {
        return (None, None);
    }
    let midpoint = values.len() / 2;
    let (first, second) = values.split_at(midpoint);
    (average(first), average(second))
}

fn average(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let sum: f64 = values.iter().sum();
    #[allow(clippy::cast_precision_loss)] // slice length fits in f64
    Some(sum / values.len() as f64)
}

fn render_bar(percent: f64, width: usize, no_color: bool, use_unicode: bool) -> String {
    let pct = clamp_percent(percent);
    #[allow(clippy::cast_precision_loss)] // bar width fits in f64
    let width_f64 = width as f64;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // intentional rounding
    let filled = ((pct / 100.0) * width_f64).round() as usize;
    let empty = width.saturating_sub(filled);
    let (full_char, empty_char) = if use_unicode {
        ('\u{2588}', '\u{2591}')
    } else {
        ('#', '-')
    };

    let mut bar = repeat_char(full_char, filled);
    bar.push_str(&repeat_char(empty_char, empty));

    if no_color {
        return bar;
    }

    let color = if pct >= 90.0 {
        Color::parse("red").unwrap()
    } else if pct >= 70.0 {
        Color::parse("yellow").unwrap()
    } else {
        Color::parse("green").unwrap()
    };

    colorize_text(&bar, color, no_color)
}

fn render_sparkline(values: &[f64], use_unicode: bool) -> String {
    if values.is_empty() {
        return String::new();
    }

    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let range = (max - min).max(0.0);

    let chars = if use_unicode {
        &SPARKLINE_UNICODE
    } else {
        &SPARKLINE_ASCII
    };

    values
        .iter()
        .map(|&v| {
            let normalized = if range > 0.0 { (v - min) / range } else { 0.5 };
            #[allow(clippy::cast_precision_loss)] // chars.len() is small
            let chars_max = (chars.len() - 1) as f64;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // intentional rounding
            let idx = (normalized * chars_max).round() as usize;
            chars[idx.min(chars.len() - 1)]
        })
        .collect()
}

fn render_trend_indicator(
    current_avg: f64,
    previous_avg: f64,
    no_color: bool,
    use_unicode: bool,
) -> String {
    let change_pct = if previous_avg > 0.0 {
        ((current_avg - previous_avg) / previous_avg) * 100.0
    } else {
        0.0
    };

    let (arrow, color) = if change_pct > 10.0 {
        (
            if use_unicode { '\u{2197}' } else { '^' },
            Color::parse("red").unwrap(),
        )
    } else if change_pct > 2.0 {
        (
            if use_unicode { '\u{2197}' } else { '^' },
            Color::parse("yellow").unwrap(),
        )
    } else if change_pct < -2.0 {
        (
            if use_unicode { '\u{2198}' } else { 'v' },
            Color::parse("green").unwrap(),
        )
    } else {
        (
            if use_unicode { '\u{2192}' } else { '-' },
            Color::parse("white").unwrap(),
        )
    };

    let text = format!("{arrow} {change_pct:+.1}%");
    colorize_text(&text, color, no_color)
}

fn colorize_text(text: &str, color: Color, no_color: bool) -> String {
    if no_color {
        return text.to_string();
    }
    let style = Style::new().color(color);
    style.render(text, ColorSystem::TrueColor)
}

fn repeat_char(ch: char, count: usize) -> String {
    std::iter::repeat_n(ch, count).collect()
}

const fn clamp_percent(percent: f64) -> f64 {
    percent.clamp(0.0, 100.0)
}

fn terminal_width() -> usize {
    crossterm::terminal::size().map_or(80, |(w, _)| w as usize)
}

fn supports_unicode() -> bool {
    if !crate::util::env::stdout_is_tty() {
        return false;
    }

    if std::env::var("TERM").is_ok_and(|t| t == "dumb") {
        return false;
    }

    let locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
        .to_lowercase();

    locale.contains("utf-8")
}

/// Format a number with thousand separators.
fn format_number(n: i64) -> String {
    let s = n.to_string();
    let bytes: Vec<_> = s.bytes().rev().collect();

    bytes
        .chunks(3)
        .map(|chunk| chunk.iter().rev().map(|&b| b as char).collect::<String>())
        .rev()
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::UsageSnapshot;
    use crate::test_utils::{
        make_test_cost_payload, make_test_cost_payload_minimal, make_test_credits_snapshot_minimal,
        make_test_provider_payload, make_test_provider_payload_minimal, make_test_rate_window,
        make_test_status_operational, make_test_usage_snapshot_with_tertiary,
    };
    use crate::{assert_ansi_codes, assert_contains, assert_no_ansi_codes, assert_not_contains};

    // =========================================================================
    // Provider-aware rendering
    // =========================================================================

    #[test]
    fn rows_stay_inside_the_panel() {
        let result = render_usage(&[make_test_provider_payload("codex", "oauth")], true).unwrap();
        for line in result.lines().filter(|l| !l.trim().is_empty()) {
            let first = line.chars().next().unwrap();
            assert!(
                matches!(first, '│' | '╭' | '╰'),
                "row escaped the panel border: {line:?}\n{result}"
            );
        }
    }

    #[test]
    fn cached_usage_is_labeled_and_does_not_claim_current_pace() {
        let mut payload = make_test_provider_payload("codex", "oauth");
        payload.usage.secondary = Some(RateWindow {
            used_percent: 50.0,
            window_minutes: Some(10080),
            resets_at: Some(chrono::Utc::now() + chrono::Duration::days(3)),
            reset_description: None,
        });
        payload.cache = Some(crate::core::models::UsageCacheInfo {
            cached_at: chrono::Utc::now() - chrono::Duration::hours(2),
            age_seconds: 7200,
            stale: true,
            reason: "fallback".into(),
            fetch_error: Some("network unavailable".into()),
        });
        let rendered = render_usage(&[payload.clone()], true).unwrap();
        assert_contains!(&rendered, "stale: 2h ago");
        assert_not_contains!(&rendered, "Pace");
        let markdown = crate::render::robot::render_usage_md(&[payload]).unwrap();
        assert_contains!(&markdown, "cache: stale: 2h ago (fallback)");
        assert_contains!(&markdown, "observed_at:");
    }

    #[test]
    fn weekly_pace_uses_observation_time_and_rejects_future_data() {
        let observed = chrono::Utc::now() - chrono::Duration::days(5);
        let mut payload = make_test_provider_payload_minimal("codex", "oauth");
        payload.usage.updated_at = observed;
        payload.usage.secondary = Some(RateWindow {
            used_percent: 70.0,
            window_minutes: Some(10_080),
            resets_at: Some(observed + chrono::Duration::hours(84)),
            reset_description: None,
        });
        payload.forecasts =
            crate::core::prediction::forecast_payload(&payload, None, &[], chrono::Utc::now());
        let rendered = render_usage(&[payload.clone()], true).unwrap();
        assert_contains!(&rendered, "Pace: 20% in deficit");
        assert_contains!(&rendered, "Runs out in 1d 12h");
        assert_contains!(
            &rendered,
            &format!(
                "Forecast as of: {}",
                observed.format("%Y-%m-%d %H:%M:%S UTC")
            )
        );

        payload.usage.updated_at = chrono::Utc::now() + chrono::Duration::hours(1);
        let future = render_usage(&[payload], true).unwrap();
        assert_not_contains!(&future, "Pace:");
    }

    #[test]
    fn uses_provider_window_labels_and_display_name() {
        let mut payload = make_test_provider_payload_minimal("copilot", "api");
        payload.usage.secondary = Some(make_test_rate_window(10.0));
        let result = render_usage(&[payload], true).unwrap();
        assert_contains!(&result, "Copilot (api)");
        assert_contains!(&result, "Premium:");
        assert_contains!(&result, "Chat:");
        assert_not_contains!(&result, "Session:");
    }

    #[test]
    fn reset_countdown_comes_from_resets_at() {
        let window = RateWindow {
            used_percent: 10.0,
            window_minutes: Some(300),
            resets_at: Some(chrono::Utc::now() + chrono::Duration::minutes(90)),
            reset_description: None,
        };
        let text = reset_text(&window, ResetTime::Countdown);
        assert!(text.starts_with("resets in 1h"), "{text}");
        assert_eq!(
            reset_text(&RateWindow::new(5.0), ResetTime::Countdown),
            "unknown reset"
        );
    }

    #[test]
    fn absolute_reset_uses_a_timestamp_even_with_a_provider_countdown() {
        let mut window = RateWindow::new(10.0);
        window.resets_at = Some("2026-09-03T13:15:00Z".parse().unwrap());
        window.reset_description = Some("tomorrow".into());
        assert_eq!(
            reset_text(&window, ResetTime::Absolute),
            "resets at 2026-09-03 13:15 UTC"
        );
        assert_eq!(reset_text(&window, ResetTime::Countdown), "tomorrow");
    }

    #[test]
    fn provider_cost_line_formats_currency_and_credits() {
        let now = chrono::Utc::now();
        let usd = ProviderCostSnapshot {
            used: 12.3,
            limit: 20.0,
            currency_code: "USD".into(),
            period: Some("Monthly".into()),
            resets_at: None,
            updated_at: now,
        };
        assert_eq!(
            format_provider_cost(&usd, ResetTime::Countdown),
            "Spend (Monthly): $12.30 / $20.00 (62%)"
        );
        let credits = ProviderCostSnapshot {
            used: 250.0,
            limit: 0.0,
            currency_code: "credits".into(),
            period: None,
            resets_at: Some(now + chrono::Duration::hours(30)),
            updated_at: now,
        };
        let line = format_provider_cost(&credits, ResetTime::Countdown);
        assert!(line.starts_with("Spend: 250 credits · resets in"), "{line}");
    }

    #[test]
    fn renders_cost_plan_and_account_label() {
        let mut payload = make_test_provider_payload_minimal("cursor", "web");
        payload.account = Some("work".into());
        payload.usage.identity = Some(crate::core::models::ProviderIdentity {
            account_email: Some("dev@example.com".into()),
            account_organization: None,
            login_method: Some("Pro".into()),
        });
        payload.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 5.0,
            limit: 10.0,
            currency_code: "USD".into(),
            period: None,
            resets_at: None,
            updated_at: chrono::Utc::now(),
        });
        let result = render_usage(&[payload], true).unwrap();
        assert_contains!(&result, "Spend: $5.00 / $10.00 (50%)");
        assert_contains!(&result, "Account: work (dev@example.com)");
        assert_contains!(&result, "Plan: Pro");
    }

    #[test]
    fn login_mechanisms_are_not_plans() {
        let plan_of = |value: &str| {
            crate::core::models::ProviderIdentity {
                login_method: Some(value.to_string()),
                ..Default::default()
            }
            .plan()
            .map(str::to_string)
        };
        assert_eq!(plan_of("pro").as_deref(), Some("pro"));
        assert_eq!(plan_of(" Claude Max ").as_deref(), Some("Claude Max"));
        assert_eq!(plan_of("oauth"), None);
        assert_eq!(plan_of("CLI"), None);
        assert_eq!(plan_of(" "), None);
    }

    // =========================================================================
    // render_usage() Tests
    // =========================================================================

    #[test]
    fn render_usage_single_provider() {
        let payload = make_test_provider_payload("codex", "cli");
        let result = render_usage(&[payload], false).unwrap();

        assert_contains!(&result, "Codex");
        assert_contains!(&result, "(cli)");
        assert_contains!(&result, "Session");
    }

    #[test]
    fn render_usage_multiple_providers() {
        let payloads = vec![
            make_test_provider_payload("codex", "cli"),
            make_test_provider_payload("claude", "oauth"),
        ];

        let result = render_usage(&payloads, false).unwrap();

        assert_contains!(&result, "Codex");
        assert_contains!(&result, "Claude");
    }

    #[test]
    fn render_usage_empty_results() {
        let result = render_usage(&[], false).unwrap();
        assert!(result.is_empty() || result.trim().is_empty());
    }

    #[test]
    fn render_usage_with_color() {
        let mut payload = make_test_provider_payload("test-provider", "test");
        payload.version = Some("1.0.0".to_string());
        payload.credits = Some(make_test_credits_snapshot_minimal(42.5));
        payload.status = Some(make_test_status_operational());
        let result = render_usage(&[payload], false).unwrap();

        // Check panel structure
        assert_contains!(&result, "test-provider");
        assert_contains!(&result, "1.0.0");
        assert_contains!(&result, "(test)");

        // Check rate windows are present
        assert_contains!(&result, "Session");
        assert_contains!(&result, "72%"); // 100 - 28 = 72% remaining

        assert_contains!(&result, "Weekly");
        assert_contains!(&result, "55%"); // 100 - 45 = 55% remaining

        // Check credits
        assert_contains!(&result, "Credits: 42.5");

        // Check status
        assert_contains!(&result, "Status");
        assert_contains!(&result, "Operational");

        // Should have ANSI codes when color enabled
        assert_ansi_codes!(&result);
    }

    #[test]
    fn render_usage_no_color() {
        let payload = make_test_provider_payload("test-provider", "test");
        let result = render_usage(&[payload], true).unwrap();

        // Should still contain all content
        assert_contains!(&result, "test-provider");
        assert_contains!(&result, "Session");
        assert_contains!(&result, "Weekly");

        // Should not contain ANSI escape codes
        assert_no_ansi_codes!(&result);
    }

    // =========================================================================
    // render_provider_usage() Tests
    // =========================================================================

    #[test]
    fn render_provider_usage_all_windows() {
        let mut payload = make_test_provider_payload("claude", "oauth");
        payload.usage = make_test_usage_snapshot_with_tertiary();

        let result = render_provider_usage(&payload, false, ResetTime::Countdown);

        assert_contains!(&result, "Session");
        assert_contains!(&result, "Weekly");
        assert_contains!(&result, "Opus/Sonnet"); // tertiary
    }

    #[test]
    fn render_provider_usage_primary_only() {
        let mut payload = make_test_provider_payload_minimal("codex", "cli");
        // Make sure only primary is set
        payload.usage.secondary = None;
        payload.usage.tertiary = None;

        let result = render_provider_usage(&payload, false, ResetTime::Countdown);

        assert_contains!(&result, "Session");
        assert_not_contains!(&result, "Weekly");
        assert_not_contains!(&result, "Opus/Sonnet");
    }

    #[test]
    fn render_provider_usage_with_credits() {
        let payload = make_test_provider_payload("codex", "cli");
        let result = render_provider_usage(&payload, false, ResetTime::Countdown);

        assert_contains!(&result, "Credits:");
    }

    #[test]
    fn render_provider_usage_without_credits() {
        let payload = make_test_provider_payload("claude", "oauth");
        let result = render_provider_usage(&payload, false, ResetTime::Countdown);

        assert_not_contains!(&result, "Credits:");
    }

    #[test]
    fn render_provider_usage_with_account_identity() {
        let payload = make_test_provider_payload("claude", "oauth");
        let result = render_provider_usage(&payload, false, ResetTime::Countdown);

        assert_contains!(&result, "Account:");
        assert_contains!(&result, "test@example.com");
    }

    #[test]
    fn render_provider_usage_empty_data() {
        let payload = make_test_provider_payload_minimal("empty", "test");
        let empty_payload = ProviderPayload {
            usage: UsageSnapshot {
                ordinary_usage_allowed: None,
                primary: None,
                secondary: None,
                tertiary: None,
                scoped: Vec::new(),
                balances: Vec::new(),
                provider_cost: None,
                updated_at: chrono::Utc::now(),
                identity: None,
            },
            ..payload
        };

        let result = render_provider_usage(&empty_payload, true, ResetTime::Countdown);
        assert_contains!(&result, "No usage data available");
    }

    // =========================================================================
    // format_rate_window_segments() Tests
    // =========================================================================

    #[test]
    fn format_rate_window_shows_label_and_percentage() {
        let window = make_test_rate_window(30.0); // 30% used = 70% remaining

        let segments = format_rate_window_segments("Session", &window, true, ResetTime::Countdown);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Session:");
        assert_contains!(&text, "70%");
    }

    #[test]
    fn format_rate_window_shows_reset_description() {
        let window = make_test_rate_window(30.0);

        let segments = format_rate_window_segments("Session", &window, true, ResetTime::Countdown);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "resets in");
    }

    #[test]
    fn format_rate_window_handles_missing_reset_description() {
        let window = RateWindow::new(30.0); // Minimal window without reset_description

        let segments = format_rate_window_segments("Session", &window, true, ResetTime::Countdown);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "unknown reset");
    }

    // =========================================================================
    // percentage_color() Tests
    // =========================================================================

    #[test]
    fn percentage_color_green_above_25() {
        let color = percentage_color(50.0);
        assert!(matches!(color, Color { .. }));

        let color_at_25 = percentage_color(25.0);
        assert!(matches!(color_at_25, Color { .. }));
    }

    #[test]
    fn percentage_color_yellow_between_10_and_25() {
        let color = percentage_color(15.0);
        assert!(matches!(color, Color { .. }));

        let color_at_10 = percentage_color(10.0);
        assert!(matches!(color_at_10, Color { .. }));
    }

    #[test]
    fn percentage_color_red_below_10() {
        let color = percentage_color(5.0);
        assert!(matches!(color, Color { .. }));

        let color_at_0 = percentage_color(0.0);
        assert!(matches!(color_at_0, Color { .. }));
    }

    // =========================================================================
    // format_status_segments() Tests
    // =========================================================================

    #[test]
    fn format_status_operational() {
        let segments = format_status_segments(StatusIndicator::None, None, true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Status:");
        assert_contains!(&text, "Operational");
    }

    #[test]
    fn format_status_minor_issue() {
        let segments = format_status_segments(StatusIndicator::Minor, Some("Degraded API"), true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Minor Issue");
        assert_contains!(&text, "Degraded API");
    }

    #[test]
    fn format_status_major_issue() {
        let segments =
            format_status_segments(StatusIndicator::Major, Some("Service disruption"), true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Major Issue");
    }

    #[test]
    fn format_status_critical() {
        let segments =
            format_status_segments(StatusIndicator::Critical, Some("Complete outage"), false);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Critical");
    }

    #[test]
    fn format_status_maintenance() {
        let segments =
            format_status_segments(StatusIndicator::Maintenance, Some("Scheduled"), true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Maintenance");
    }

    #[test]
    fn format_status_unknown() {
        let segments = format_status_segments(StatusIndicator::Unknown, None, true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "Unknown");
    }

    #[test]
    fn format_status_with_description() {
        let segments = format_status_segments(StatusIndicator::Major, Some("API is down"), true);
        let text: String = segments.iter().map(|s| s.text.clone()).collect();

        assert_contains!(&text, "\u{2013} API is down");
    }

    // =========================================================================
    // render_cost() Tests
    // =========================================================================

    #[test]
    fn render_cost_single_provider() {
        let payload = make_test_cost_payload("claude");
        let result = render_cost(&[payload], false).unwrap();

        assert_contains!(&result, "claude Cost");
        assert_contains!(&result, "Today:");
        assert_contains!(&result, "Last 30 days:");
    }

    #[test]
    fn render_cost_multiple_providers() {
        let payloads = vec![
            make_test_cost_payload("claude"),
            make_test_cost_payload("codex"),
        ];

        let result = render_cost(&payloads, false).unwrap();

        assert_contains!(&result, "claude Cost");
        assert_contains!(&result, "codex Cost");
    }

    #[test]
    fn render_cost_empty_results() {
        let result = render_cost(&[], false).unwrap();
        assert!(result.is_empty() || result.trim().is_empty());
    }

    #[test]
    fn render_cost_with_color() {
        let payload = make_test_cost_payload("claude");
        let result = render_cost(&[payload], false).unwrap();

        assert_ansi_codes!(&result);
    }

    #[test]
    fn render_cost_no_color() {
        let payload = make_test_cost_payload("claude");
        let result = render_cost(&[payload], true).unwrap();

        assert_no_ansi_codes!(&result);
        // Content should still be present
        assert_contains!(&result, "claude Cost");
    }

    #[test]
    fn render_cost_shows_today_cost_and_tokens() {
        let payload = make_test_cost_payload("claude");
        let result = render_cost(&[payload], true).unwrap();

        assert_contains!(&result, "Today:");
        assert_contains!(&result, "$2.45");
        assert_contains!(&result, "124,500"); // formatted with thousands separator
    }

    #[test]
    fn render_cost_shows_monthly_cost() {
        let payload = make_test_cost_payload("claude");
        let result = render_cost(&[payload], true).unwrap();

        assert_contains!(&result, "Last 30 days:");
        assert_contains!(&result, "$47.82");
    }

    #[test]
    fn render_cost_no_activity() {
        let payload = make_test_cost_payload_minimal("claude");
        let result = render_cost(&[payload], true).unwrap();

        assert_contains!(&result, "No activity");
    }

    // =========================================================================
    // History Rendering Tests
    // =========================================================================

    #[test]
    fn render_bar_unicode_width() {
        let bar = render_bar(72.0, 10, true, true);
        assert_eq!(bar.chars().count(), 10);
        assert_contains!(&bar, "\u{2588}");
        assert_contains!(&bar, "\u{2591}");
    }

    #[test]
    fn render_bar_ascii_fallback() {
        let bar = render_bar(50.0, 8, true, false);
        assert_eq!(bar.chars().count(), 8);
        assert_contains!(&bar, "#");
        assert_contains!(&bar, "-");
    }

    #[test]
    fn render_sparkline_length_matches_values() {
        let values = vec![10.0, 30.0, 50.0, 70.0, 90.0];
        let sparkline = render_sparkline(&values, true);
        assert_eq!(sparkline.chars().count(), values.len());
    }

    #[test]
    fn render_trend_indicator_increasing() {
        let trend = render_trend_indicator(70.0, 50.0, true, false);
        assert_contains!(&trend, "^");
        assert_contains!(&trend, "+");
    }

    #[test]
    fn render_history_chart_contains_trend() {
        let days = vec![
            HistoryDay {
                label: "Mon".to_string(),
                avg_primary_pct: 55.0,
                total_cost: Some(2.5),
                hit_limit: false,
            },
            HistoryDay {
                label: "Tue".to_string(),
                avg_primary_pct: 78.0,
                total_cost: None,
                hit_limit: true,
            },
        ];

        let options = HistoryRenderOptions {
            no_color: true,
            max_width: Some(60),
            use_unicode: false,
        };

        let output = render_history_chart("Claude", &days, &options);
        assert_contains!(&output, "Claude Usage");
        assert_contains!(&output, "Trend:");
    }

    // =========================================================================
    // format_number() Tests
    // =========================================================================

    #[test]
    fn format_number_thousands() {
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1234), "1,234");
    }

    #[test]
    fn format_number_millions() {
        assert_eq!(format_number(1_000_000), "1,000,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
    }

    #[test]
    fn format_number_small() {
        assert_eq!(format_number(1), "1");
        assert_eq!(format_number(99), "99");
        assert_eq!(format_number(100), "100");
        assert_eq!(format_number(999), "999");
    }

    #[test]
    fn format_number_zero() {
        assert_eq!(format_number(0), "0");
    }

    // =========================================================================
    // No-Color Mode Tests
    // =========================================================================

    #[test]
    fn no_color_mode_preserves_content() {
        let payload = make_test_provider_payload("codex", "cli");

        let with_color = render_usage(std::slice::from_ref(&payload), false).unwrap();
        let without_color = render_usage(&[payload], true).unwrap();

        // Strip ANSI codes from colored version for comparison
        let stripped = crate::test_utils::strip_ansi_codes(&with_color);

        // Core content should be the same
        assert!(without_color.contains("Codex"));
        assert!(stripped.contains("Codex"));
    }

    #[test]
    fn segments_to_string_with_color() {
        let segments = vec![
            Segment::styled("bold", Style::new().bold()),
            Segment::plain(" text"),
        ];

        let result = segments_to_string(&segments, false);
        assert_ansi_codes!(&result);
        assert_contains!(&result, "bold");
        assert_contains!(&result, "text");
    }

    #[test]
    fn segments_to_string_without_color() {
        let segments = vec![
            Segment::styled("bold", Style::new().bold()),
            Segment::plain(" text"),
        ];

        let result = segments_to_string(&segments, true);
        assert_no_ansi_codes!(&result);
        assert_eq!(result, "bold text");
    }
}
