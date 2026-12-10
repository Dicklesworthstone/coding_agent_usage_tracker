//! Provider panel widget for the TUI dashboard.

use chrono::{DateTime, Utc};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, Paragraph, Widget, Wrap},
};

use super::fleet::{QuotaState, StoredPanel, age_seconds};
use crate::core::models::{ProviderPayload, RateWindow};
use crate::core::prediction::{ForecastStatus, UsageForecast};
use crate::core::provider::Provider;

/// A selected token account is authoritative even when its provider cannot
/// return an email address. Share the same identity with refresh selection.
pub(super) fn account_label(payload: &ProviderPayload) -> Option<&str> {
    payload
        .account
        .as_deref()
        .filter(|label| !label.trim().is_empty())
        .or_else(|| {
            payload
                .usage
                .identity
                .as_ref()
                .and_then(|identity| identity.account_email.as_deref())
                .filter(|email| !email.trim().is_empty())
        })
}

/// A panel displaying a single provider's usage information.
pub struct ProviderPanel<'a> {
    /// The provider data to display.
    payload: &'a ProviderPayload,
    /// Whether this panel is currently selected.
    selected: bool,
    stored: Option<&'a StoredPanel>,
}

impl<'a> ProviderPanel<'a> {
    /// Create a new provider panel.
    #[must_use]
    pub const fn new(payload: &'a ProviderPayload, selected: bool) -> Self {
        Self {
            payload,
            selected,
            stored: None,
        }
    }

    pub(super) const fn with_stored(mut self, stored: &'a StoredPanel) -> Self {
        self.stored = Some(stored);
        self
    }

    /// Get the color for a usage percentage.
    fn usage_color(percent: f64) -> Color {
        if percent <= 25.0 {
            Color::Red
        } else if percent <= 50.0 {
            Color::Yellow
        } else {
            Color::Green
        }
    }

    /// Count down from an actual reset timestamp. A quota's window length
    /// cannot establish when the current window ends.
    fn reset_text(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
        let Some(reset) = resets_at else {
            return "reset unknown".to_string();
        };
        let seconds = (reset - now).num_seconds();
        if seconds <= 0 {
            return "reset passed; refresh usage".to_string();
        }
        if seconds < 60 {
            return format!("resets in {seconds}s");
        }
        let minutes = seconds.saturating_add(59) / 60;
        match minutes {
            0..60 => format!("resets in {minutes}m"),
            60..1440 => format!("resets in {}h {}m", minutes / 60, minutes % 60),
            _ => format!("resets in {}d {}h", minutes / 1440, minutes % 1440 / 60),
        }
    }

    fn window_line(label: &str, window: &RateWindow, now: DateTime<Utc>) -> Line<'static> {
        let (remaining, color) = if window.used_percent.is_finite() && window.used_percent >= 0.0 {
            let remaining = window.remaining_percent();
            (
                format!("{remaining:.0}% left"),
                Self::usage_color(remaining),
            )
        } else {
            ("unknown".to_string(), Color::DarkGray)
        };
        Line::from(vec![
            Span::raw(format!("{label}: ")),
            Span::styled(
                remaining,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("; {}", Self::reset_text(window.resets_at, now))),
        ])
    }

    fn forecast_lines(
        label: &str,
        forecast: &UsageForecast,
        resets_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> [Line<'static>; 2] {
        let reset_passed = resets_at.is_some_and(|reset| reset <= now);
        let color = if reset_passed {
            Color::DarkGray
        } else {
            match forecast.status {
                ForecastStatus::LimitReached => Color::Red,
                ForecastStatus::Exhausting => Color::Yellow,
                ForecastStatus::Sustainable => Color::Green,
                ForecastStatus::InsufficientData | ForecastStatus::ResetPassed => Color::DarkGray,
            }
        };
        let summary = if reset_passed {
            "Reset passed; refresh usage".to_string()
        } else {
            forecast.summary()
        };
        [
            Line::from(format!("Forecast {label}:")),
            Line::from(Span::styled(
                format!("  {summary}"),
                Style::default().fg(color),
            )),
        ]
    }

    fn append_quotas(
        &self,
        lines: &mut Vec<Line<'static>>,
        provider: Option<Provider>,
        now: DateTime<Utc>,
    ) {
        let usage = &self.payload.usage;
        let primary_label = provider.map_or("Session", Provider::session_label);
        if let Some(primary) = &usage.primary {
            lines.push(Self::window_line(primary_label, primary, now));
        }

        if let Some(secondary) = &usage.secondary {
            let label = provider.map_or("Weekly", Provider::weekly_label);
            lines.push(Self::window_line(label, secondary, now));
        }

        if let Some(tertiary) = &usage.tertiary {
            let label = provider
                .and_then(Provider::tertiary_label)
                .unwrap_or("Other");
            lines.push(Self::window_line(label, tertiary, now));
        }

        // Model-scoped quotas (Claude's weekly Fable/Opus allowances), worst
        // first. One of these can be spent while Session and Weekly still read
        // as idle, which is when an account looks available and is not (#11).
        let mut scoped: Vec<_> = usage.scoped.iter().collect();
        scoped.sort_by(|a, b| b.window.used_percent.total_cmp(&a.window.used_percent));
        for scoped in scoped {
            let label = scoped.kind.as_ref().map_or_else(
                || scoped.label.clone(),
                |kind| format!("{} ({kind})", scoped.label),
            );
            lines.push(Self::window_line(&label, &scoped.window, now));
        }

        if let Some(cost) = &usage.provider_cost {
            let amount = if cost.limit > 0.0 {
                format!("{:.2}/{:.2} {}", cost.used, cost.limit, cost.currency_code)
            } else {
                format!("{:.2} {} used (uncapped)", cost.used, cost.currency_code)
            };
            lines.push(Line::from(format!("Spend: {amount}")));
            lines.push(Line::from(Self::reset_text(cost.resets_at, now)));
        }

        for balance in &usage.balances {
            let scope = crate::render::safe_text(&balance.scope, false);
            let currency = crate::render::safe_text(&balance.currency_code, false);
            lines.push(Line::from(format!(
                "{scope}: {:.2} {currency} remaining",
                balance.remaining
            )));
        }

        if !usage.has_quota() && usage.balances.is_empty() && self.payload.credits.is_none() {
            lines.push(Line::from(Span::styled(
                "No usage data",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    fn append_forecasts(
        &self,
        lines: &mut Vec<Line<'static>>,
        provider: Option<Provider>,
        now: DateTime<Utc>,
    ) {
        let usage = &self.payload.usage;
        let primary_label = provider.map_or("Session", Provider::session_label);
        // These estimates describe the live observation at the displayed time.
        // Cached observations and future-dated estimates cannot be forecasts.
        if self.payload.cache.is_none()
            && usage.updated_at <= now
            && let Some(forecasts) = &self.payload.forecasts
            && forecasts.forecast_as_of <= now
        {
            lines.push(Line::from(format!(
                "Forecast as of {} UTC",
                forecasts.forecast_as_of.format("%H:%M:%S")
            )));
            if let Some(primary) = &forecasts.primary_forecast {
                lines.extend(Self::forecast_lines(
                    primary_label,
                    primary,
                    usage.primary.as_ref().and_then(|window| window.resets_at),
                    now,
                ));
            }
            if let Some(secondary) = &forecasts.secondary_forecast {
                lines.extend(Self::forecast_lines(
                    provider.map_or("Weekly", Provider::weekly_label),
                    secondary,
                    usage.secondary.as_ref().and_then(|window| window.resets_at),
                    now,
                ));
            }
            if let Some(tertiary) = &forecasts.tertiary_forecast {
                let label = provider
                    .and_then(Provider::tertiary_label)
                    .unwrap_or("Other");
                lines.extend(Self::forecast_lines(
                    label,
                    tertiary,
                    usage.tertiary.as_ref().and_then(|window| window.resets_at),
                    now,
                ));
            }
            for scoped in &forecasts.scoped_forecasts {
                let label = scoped.scope.kind.as_ref().map_or_else(
                    || scoped.scope.label.clone(),
                    |kind| format!("{} ({kind})", scoped.scope.label),
                );
                lines.extend(Self::forecast_lines(
                    &label,
                    &scoped.forecast,
                    scoped.scope.window.resets_at,
                    now,
                ));
            }
            if let Some(cost) = &forecasts.provider_cost_forecast {
                lines.extend(Self::forecast_lines(
                    "Spend cap",
                    &cost.forecast,
                    cost.budget.resets_at,
                    now,
                ));
            }
            if let Some(error) = &forecasts.history_error {
                lines.push(Line::from(format!("Forecast history: {error}")));
            }
        }
    }

    /// Build usage lines for display.
    fn build_usage_lines(&self, now: DateTime<Utc>) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let usage = &self.payload.usage;
        let provider = Provider::from_cli_name(&self.payload.provider).ok();
        if usage.ordinary_usage_allowed == Some(false) {
            lines.push(Line::from("Ordinary usage blocked by provider"));
        }

        if let Some(account) = account_label(self.payload) {
            lines.push(Line::from(format!("Account: {account}")));
        }
        if let Some(email) = usage
            .identity
            .as_ref()
            .and_then(|identity| identity.account_email.as_deref())
            .filter(|email| Some(*email) != account_label(self.payload))
        {
            lines.push(Line::from(format!("Email: {email}")));
        }
        if let Some(stored) = self.stored {
            let coverage = if stored.complete {
                "full snapshot"
            } else {
                "partial snapshot"
            };
            lines.push(Line::from(format!(
                "Saved: {} UTC ({}s ago)",
                stored.observed_at.format("%Y-%m-%d %H:%M:%S"),
                age_seconds(stored.observed_at, now),
            )));
            lines.push(Line::from(format!("Coverage: {coverage}")));
            let color = match stored.assessment.state {
                QuotaState::Available => Color::Green,
                QuotaState::NearLimit => Color::Yellow,
                QuotaState::LimitReached | QuotaState::Blocked => Color::Red,
                QuotaState::Stale | QuotaState::Unknown => Color::DarkGray,
            };
            lines.push(Line::from(Span::styled(
                stored.assessment.detail,
                Style::default().fg(color),
            )));
        } else if let Some(cache) = &self.payload.cache {
            lines.push(Line::from(Span::styled(
                format!("[{}]", cache.label()),
                Style::default().fg(Color::Yellow),
            )));
        }

        self.append_quotas(&mut lines, provider, now);
        self.append_forecasts(&mut lines, provider, now);

        if let Some(stored) = self.stored {
            lines.push(Line::from(format!("Account ID: {}", stored.account_id)));
        }

        if let Some(warning) = &self.payload.auth_warning {
            lines.push(Line::from(Span::styled(
                format!("Auth: {warning}"),
                Style::default().fg(Color::Yellow),
            )));
        }

        // Factory converts its prepaid cents to USD. Other scalar balances are native credits.
        if let Some(credits) = &self.payload.credits {
            let remaining = credits.remaining;
            lines.push(Line::from(vec![
                Span::raw("Credits: "),
                Span::styled(
                    if provider == Some(Provider::Factory) {
                        format!("${remaining:.2}")
                    } else {
                        format!("{remaining:.2}")
                    },
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        // Status info
        if let Some(status) = &self.payload.status {
            use crate::core::models::StatusIndicator;
            let (status_icon, status_color) = match &status.indicator {
                StatusIndicator::None => ("✓", Color::Green),
                StatusIndicator::Minor => ("⚠", Color::Yellow),
                StatusIndicator::Major | StatusIndicator::Critical => ("✗", Color::Red),
                StatusIndicator::Maintenance => ("🔧", Color::Blue),
                StatusIndicator::Unknown => ("?", Color::DarkGray),
            };
            let description = status.description.as_deref().unwrap_or("Unknown status");
            lines.push(Line::from(vec![
                Span::styled(status_icon, Style::default().fg(status_color)),
                Span::raw(" "),
                Span::raw(description.to_string()),
            ]));
        }

        lines
    }
}

impl Widget for ProviderPanel<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        // Build the provider name for the title
        let provider_name = &self.payload.provider;
        let source = &self.payload.source;
        let title = account_label(self.payload).map_or_else(
            || format!(" {provider_name} ({source}) "),
            |account| format!(" {provider_name} / {account} ({source}) "),
        );

        // Create the block with appropriate styling
        let border_style = if self.selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border_style);

        let inner = block.inner(area);
        block.render(area, buf);

        // Render the main content
        let gauge_height = u16::from(self.payload.usage.primary.is_some());
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(gauge_height), Constraint::Min(0)])
            .split(inner);

        // Render usage gauge if available
        let usage = &self.payload.usage;
        if let Some(primary) = &usage.primary
            && primary.used_percent.is_finite()
            && primary.used_percent >= 0.0
        {
            let remaining = primary.remaining_percent();
            let used = 100.0 - remaining;
            let color = if self.stored.is_some_and(|stored| {
                matches!(
                    stored.assessment.state,
                    QuotaState::Stale | QuotaState::Unknown
                )
            }) {
                Color::DarkGray
            } else {
                Self::usage_color(remaining)
            };

            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // percentage is 0-100
            let used_pct = used as u16;
            let label = Provider::from_cli_name(&self.payload.provider)
                .map_or("Session", Provider::session_label);
            let gauge = Gauge::default()
                .gauge_style(Style::default().fg(color))
                .percent(used_pct)
                .label(format!("{label}: {used:.0}% used"));

            gauge.render(chunks[0], buf);
        }

        // Render usage details
        let lines = self.build_usage_lines(Utc::now());
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        paragraph.render(chunks[1], buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{
        ProviderCostSnapshot, ProviderIdentity, ScopedWindow, UsageCacheInfo,
    };
    use crate::core::prediction::{ForecastMethod, UsageForecasts};
    use crate::test_utils::make_test_provider_payload_minimal;
    use chrono::Duration;
    use ratatui::buffer::Buffer;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn text(payload: &ProviderPayload, now: DateTime<Utc>) -> String {
        ProviderPanel::new(payload, true)
            .build_usage_lines(now)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn forecast_payload() -> ProviderPayload {
        let mut payload = make_test_provider_payload_minimal("claude", "oauth");
        payload.usage.updated_at = now();
        payload.usage.primary = Some(RateWindow {
            used_percent: 70.0,
            window_minutes: Some(300),
            resets_at: Some(now() + Duration::hours(2)),
            reset_description: None,
        });
        payload.forecasts = Some(UsageForecasts {
            forecast_as_of: now(),
            primary_forecast: Some(UsageForecast {
                status: ForecastStatus::Exhausting,
                method: Some(ForecastMethod::RecentHistory),
                velocity_percent_per_hour: Some(20.0),
                time_to_limit_seconds: Some(5400.0),
                will_last_to_reset: Some(false),
                historical_range: None,
            }),
            secondary_forecast: None,
            tertiary_forecast: None,
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        });
        payload
    }

    #[test]
    fn saved_account_labels_are_visible_without_provider_identity() {
        let mut payload = make_test_provider_payload_minimal("claude", "oauth");
        payload.account = Some("team-work".to_string());
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        ProviderPanel::new(&payload, true).render(area, &mut buffer);
        let rendered: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(rendered.contains("claude / team-work (oauth)"));
        assert!(rendered.contains("Account: team-work"));

        payload.usage.identity = Some(ProviderIdentity {
            account_email: Some("person@example.test".to_string()),
            ..ProviderIdentity::default()
        });
        assert_eq!(account_label(&payload), Some("team-work"));
        let rendered = text(&payload, now());
        assert!(rendered.contains("Account: team-work"));
        assert!(rendered.contains("Email: person@example.test"));
        payload.account = None;
        assert_eq!(account_label(&payload), Some("person@example.test"));
        assert!(!text(&payload, now()).contains("Email:"));
    }

    #[test]
    fn wallet_panels_show_credit_units_and_each_currency_balance() {
        let mut payload = make_test_provider_payload_minimal("kimik2", "api");
        payload.usage = crate::core::models::UsageSnapshot::empty();
        payload.credits = Some(crate::core::models::CreditsSnapshot {
            remaining: 4523.0,
            events: Vec::new(),
            updated_at: now(),
        });
        let rendered = text(&payload, now());
        assert!(rendered.contains("Credits: 4523.00"));
        assert!(!rendered.contains('$'));
        assert!(!rendered.contains("No usage data"));

        payload.provider = "factory".into();
        assert!(text(&payload, now()).contains("Credits: $4523.00"));

        payload.provider = "amp".into();
        payload.credits = None;
        for (scope, remaining) in [("Personal", 0.0), ("Workspace: Studio", 12.5)] {
            payload
                .usage
                .balances
                .push(crate::core::models::CreditBalance {
                    scope: scope.into(),
                    remaining,
                    currency_code: "USD".into(),
                });
        }
        let rendered = text(&payload, now());
        assert!(rendered.contains("Personal: 0.00 USD remaining"));
        assert!(rendered.contains("Workspace: Studio: 12.50 USD remaining"));
        assert!(!rendered.contains("No usage data"));
        assert!(!rendered.contains("% left"));
    }

    #[test]
    fn reset_countdown_uses_the_deadline_and_changes_as_time_passes() {
        let window = RateWindow {
            used_percent: 25.0,
            window_minutes: Some(300),
            resets_at: Some(now() + Duration::minutes(90)),
            reset_description: None,
        };
        assert_eq!(
            ProviderPanel::reset_text(window.resets_at, now()),
            "resets in 1h 30m"
        );
        assert_eq!(
            ProviderPanel::reset_text(window.resets_at, now() + Duration::minutes(60)),
            "resets in 30m"
        );
        assert_eq!(
            ProviderPanel::reset_text(window.resets_at, now() + Duration::minutes(90)),
            "reset passed; refresh usage"
        );
        assert_eq!(ProviderPanel::reset_text(None, now()), "reset unknown");
        let mut payload = make_test_provider_payload_minimal("claude", "oauth");
        payload.usage.primary = Some(RateWindow {
            resets_at: None,
            ..window
        });
        let rendered = text(&payload, now());
        assert!(rendered.contains("reset unknown"));
        assert!(!rendered.contains("5h"));
    }

    #[test]
    fn window_labels_match_the_provider_and_scoped_only_usage_is_not_empty() {
        let mut payload = make_test_provider_payload_minimal("gemini", "oauth");
        payload.usage.secondary = Some(RateWindow::new(25.0));
        payload.usage.tertiary = Some(RateWindow::new(50.0));
        let rendered = text(&payload, now());
        assert!(rendered.contains("Pro:"));
        assert!(rendered.contains("Flash:"));
        assert!(rendered.contains("Flash Lite:"));
        assert!(!rendered.contains("Weekly:"));

        payload.usage.primary = None;
        payload.usage.secondary = None;
        payload.usage.tertiary = None;
        payload.usage.scoped.push(ScopedWindow {
            label: "Fable".to_string(),
            kind: Some("weekly".to_string()),
            severity: None,
            is_active: true,
            window: RateWindow::new(100.0),
        });
        let rendered = text(&payload, now());
        assert!(rendered.contains("Fable (weekly): 0% left"));
        assert!(!rendered.contains("No usage data"));

        payload.usage.scoped.clear();
        payload.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 8.0,
            limit: 10.0,
            currency_code: "credits".to_string(),
            period: None,
            resets_at: None,
            updated_at: now(),
        });
        let rendered = text(&payload, now());
        assert!(rendered.contains("Spend: 8.00/10.00 credits"));
        assert!(!rendered.contains("No usage data"));
    }

    #[test]
    fn forecasts_keep_their_evidence_and_do_not_survive_cache_or_reset_boundaries() {
        let mut payload = forecast_payload();
        let rendered = text(&payload, now());
        assert!(rendered.contains("Forecast as of 12:00:00 UTC"));
        assert!(rendered.contains("Forecast Session:"));
        assert!(rendered.contains("before reset (recent history)"));

        let after_reset = text(&payload, now() + Duration::hours(3));
        assert!(after_reset.contains("Reset passed; refresh usage"));
        assert!(!after_reset.contains("until limit"));

        payload.cache = Some(UsageCacheInfo {
            cached_at: now(),
            age_seconds: 120,
            stale: true,
            reason: "fallback".to_string(),
            fetch_error: Some("network unavailable".to_string()),
        });
        let cached = text(&payload, now() + Duration::minutes(2));
        assert!(cached.contains("stale:"));
        assert!(!cached.contains("Forecast"));

        payload.cache = None;
        payload.usage.updated_at = now() + Duration::minutes(5);
        assert!(!text(&payload, now()).contains("Forecast"));
        payload.usage.updated_at = now();
        payload.forecasts.as_mut().unwrap().forecast_as_of = now() + Duration::minutes(5);
        assert!(!text(&payload, now()).contains("Forecast"));
    }

    #[test]
    fn weekly_and_tertiary_forecasts_keep_provider_labels_and_separate_resets() {
        let mut payload = forecast_payload();
        payload.provider = "factory".into();
        payload.usage.secondary = Some(RateWindow {
            resets_at: Some(now() + Duration::days(1)),
            ..RateWindow::new(90.0)
        });
        payload.usage.tertiary = Some(RateWindow {
            resets_at: Some(now() + Duration::minutes(30)),
            ..RateWindow::new(100.0)
        });
        let forecasts = payload.forecasts.as_mut().unwrap();
        forecasts.secondary_forecast = Some(UsageForecast {
            status: ForecastStatus::Exhausting,
            method: Some(ForecastMethod::RecentHistory),
            velocity_percent_per_hour: Some(50.0),
            time_to_limit_seconds: Some(720.0),
            will_last_to_reset: Some(false),
            historical_range: None,
        });
        forecasts.tertiary_forecast = Some(UsageForecast {
            status: ForecastStatus::LimitReached,
            method: Some(ForecastMethod::CurrentUsage),
            velocity_percent_per_hour: None,
            time_to_limit_seconds: Some(0.0),
            will_last_to_reset: Some(false),
            historical_range: None,
        });

        let rendered = text(&payload, now());
        assert!(rendered.contains(
            "Forecast Standard (7-day):\n  ~12m until limit before reset (recent history)"
        ));
        assert!(rendered.contains("Forecast Standard (30-day):\n  Limit reached"));
        let later = text(&payload, now() + Duration::hours(1));
        assert!(later.contains("Forecast Standard (7-day):\n  ~12m until limit"));
        assert!(later.contains("Forecast Standard (30-day):\n  Reset passed; refresh usage"));
    }
}
