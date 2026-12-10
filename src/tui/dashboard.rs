//! Dashboard widget for the TUI.

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap},
};

use crate::cli::watch::MonitoredBudget;
use crate::core::models::ProviderPayload;
use crate::core::quota_alerts::QuotaAlert;

use super::fleet::{FleetView, age_seconds};
use super::history::HistoryState;
use super::provider_panel::{ProviderPanel, account_label};

const MIN_PANEL_HEIGHT: u16 = 14;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionMode {
    Preview,
    Applying,
    Notice,
}

fn selection_area(area: Rect, text: &str) -> Rect {
    let required_width = text
        .lines()
        .take(3)
        .map(|line| Line::from(line).width())
        .max()
        .unwrap_or(0);
    let width = u16::try_from(required_width.saturating_add(2))
        .unwrap_or(u16::MAX)
        .max(76)
        .min(area.width);
    let height = area.height.min(17);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

/// Target, provider and previous default must all fit before consent is enabled.
pub(super) fn selection_can_confirm(area: Rect, text: &str) -> bool {
    let dialog = selection_area(area, text);
    dialog.height >= 10
        && text
            .lines()
            .take(3)
            .all(|line| Line::from(line).width() <= usize::from(dialog.width.saturating_sub(2)))
}

/// Keep keyboard navigation and the rendered grid on the same column count.
pub(super) const fn grid_columns(width: u16) -> usize {
    match width {
        160.. => 4,
        120.. => 3,
        80.. => 2,
        _ => 1,
    }
}

/// The main dashboard layout.
pub struct Dashboard<'a> {
    /// Provider payloads to display.
    payloads: &'a [ProviderPayload],
    /// Any error messages to display.
    errors: &'a [String],
    /// Currently selected panel index.
    selected: usize,
    /// Last update timestamp.
    last_update: Option<chrono::DateTime<chrono::Utc>>,
    /// Show help overlay.
    show_help: bool,
    /// Give the selected account the full content area.
    show_details: bool,
    /// Saved fleet observations and connection state, when reading a daemon.
    fleet: Option<&'a FleetView>,
    /// Account history replaces quota details without shrinking either panel.
    history: Option<(&'a HistoryState, bool)>,
    /// Recent detections are historical warnings, not fetch failures.
    alerts: &'a [QuotaAlert],
    /// Current local budget check; absent for daemon viewers and offline mode.
    budget: Option<&'a MonitoredBudget>,
    /// Only direct live views may preview a saved default selection.
    allow_selection: bool,
    /// Immutable default-selection preview or its visible outcome.
    selection: Option<(&'a str, SelectionMode)>,
}

impl<'a> Dashboard<'a> {
    /// Create a new dashboard.
    #[must_use]
    pub const fn new(
        payloads: &'a [ProviderPayload],
        errors: &'a [String],
        selected: usize,
        last_update: Option<chrono::DateTime<chrono::Utc>>,
        show_help: bool,
    ) -> Self {
        Self {
            payloads,
            errors,
            selected,
            last_update,
            show_help,
            show_details: false,
            fleet: None,
            history: None,
            alerts: &[],
            budget: None,
            allow_selection: false,
            selection: None,
        }
    }

    /// Expand the selected account while preserving its position in the grid.
    #[must_use]
    pub const fn with_details(mut self, show_details: bool) -> Self {
        self.show_details = show_details;
        self
    }

    pub(super) const fn with_fleet(mut self, fleet: &'a FleetView) -> Self {
        self.fleet = Some(fleet);
        self
    }

    pub(super) const fn with_history(mut self, history: &'a HistoryState, pending: bool) -> Self {
        self.history = Some((history, pending));
        self
    }

    pub(super) const fn with_alerts(mut self, alerts: &'a [QuotaAlert]) -> Self {
        self.alerts = alerts;
        self
    }

    pub(super) const fn with_budget(mut self, budget: &'a MonitoredBudget) -> Self {
        self.budget = Some(budget);
        self
    }

    pub(super) const fn with_default_selection(mut self, allowed: bool) -> Self {
        self.allow_selection = allowed;
        self
    }

    pub(super) const fn with_selection(mut self, text: &'a str, mode: SelectionMode) -> Self {
        self.selection = Some((text, mode));
        self
    }

    /// Return the first visible account and its page's panel areas. Paging
    /// keeps accounts readable instead of shrinking every panel to a few rows.
    fn calculate_grid(&self, area: Rect) -> (usize, Vec<Rect>) {
        let num_providers = self.payloads.len();
        if num_providers == 0 {
            return (0, Vec::new());
        }

        let selected = self.selected.min(num_providers - 1);
        if self.show_details {
            return (selected, vec![area]);
        }
        let cols = grid_columns(area.width).min(num_providers);
        let rows = usize::from(area.height / MIN_PANEL_HEIGHT)
            .max(1)
            .min(num_providers.div_ceil(cols));
        let page_size = rows * cols;
        let first = selected / page_size * page_size;
        let end = first.saturating_add(page_size).min(num_providers);

        // Create row constraints
        let row_constraints: Vec<Constraint> = (0..rows).map(|_| Constraint::Fill(1)).collect();

        let row_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(row_constraints)
            .split(area);

        // Create column constraints for each row
        let mut panel_areas = Vec::with_capacity(end - first);
        for (row_idx, row_area) in row_chunks.iter().enumerate() {
            let start_idx = first + row_idx * cols;
            if start_idx >= end {
                break;
            }
            let end_idx = (start_idx + cols).min(end);
            let items_in_row = end_idx - start_idx;

            if items_in_row == 0 {
                break;
            }

            // Keep the last row aligned with the columns used for navigation.
            let col_constraints: Vec<Constraint> = (0..cols).map(|_| Constraint::Fill(1)).collect();

            let col_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(col_constraints)
                .split(*row_area);

            panel_areas.extend(col_chunks.iter().take(items_in_row).copied());
        }

        (first, panel_areas)
    }

    fn render_content(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        if let Some((history, pending)) = self.history {
            let label = self
                .payloads
                .get(self.selected)
                .and_then(account_label)
                .unwrap_or("Account");
            history.render(label, pending, area, buf);
            return;
        }
        let (first, panel_areas) = self.calculate_grid(area);
        if self.fleet.is_some() && self.payloads.is_empty() {
            Paragraph::new("No saved account observations for this view.\nThe daemon records identified accounts as usage is captured; Tab changes the provider filter.")
                .wrap(Wrap { trim: false })
                .block(Block::default().title(" Observed accounts ").borders(Borders::ALL))
                .render(area, buf);
        }
        for (i, (payload, panel_area)) in self
            .payloads
            .iter()
            .skip(first)
            .zip(panel_areas.iter())
            .enumerate()
        {
            let mut panel = ProviderPanel::new(payload, first + i == self.selected);
            if let Some(stored) = self.fleet.and_then(|fleet| fleet.panels.get(first + i)) {
                panel = panel.with_stored(stored);
            }
            panel.render(*panel_area, buf);
        }
    }

    /// Render the header.
    #[allow(clippy::unused_self)] // method for consistent API with other render methods
    fn render_header(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let title = Line::from(vec![
            Span::styled(
                " caut dashboard ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("                                        "),
            Span::styled("[?] Help  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[r] Refresh  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[q] Quit", Style::default().fg(Color::DarkGray)),
        ]);

        let header = Paragraph::new(title).style(Style::default().bg(Color::DarkGray));
        header.render(area, buf);
    }

    /// Render the footer.
    fn render_footer(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let update_text = self.last_update.map_or_else(
            || "Fetching...".to_string(),
            |ts| {
                let now = chrono::Utc::now();
                let secs_ago = (now - ts).num_seconds().max(0);
                let label = if self.fleet.is_some() {
                    "Oldest observation"
                } else {
                    "Last updated"
                };
                format!("{label}: {secs_ago}s ago")
            },
        );

        let selection = if self.payloads.is_empty() {
            "No accounts".to_string()
        } else {
            format!("Account {}/{}", self.selected + 1, self.payloads.len())
        };
        let action = if self.show_details { "grid" } else { "details" };
        let history_action = if self.history.is_some() {
            "  H: quota details"
        } else if self.fleet.is_some() {
            "  H: history"
        } else {
            ""
        };
        let selection_action = if self.allow_selection {
            "  s: caut default"
        } else {
            ""
        };
        let footer = Line::from(vec![
            Span::raw(format!(" {selection} | ")),
            Span::styled(update_text, Style::default().fg(Color::DarkGray)),
            Span::raw(" | "),
            Span::styled(
                format!("Enter: {action}{history_action}{selection_action}  r: refresh"),
                Style::default().fg(Color::DarkGray),
            ),
        ]);

        let paragraph = Paragraph::new(footer);
        paragraph.render(area, buf);
    }

    fn render_fleet(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let Some(fleet) = self.fleet else {
            return;
        };
        let counts = &fleet.counts;
        let collector = fleet.last_refresh.map_or_else(
            || "collector: no refresh yet".to_string(),
            |time| format!("collector: {}s ago", age_seconds(time, chrono::Utc::now())),
        );
        let lines = vec![
            Line::from(format!("{} | {collector}", fleet.connection)),
            Line::from(format!(
                "Accounts {}/{} | OK {} | Near {} | Limit {} | Blocked {} | Stale {} | Unknown {}",
                fleet.panels.len(),
                fleet.total_accounts,
                counts.available,
                counts.near_limit,
                counts.limit_reached,
                counts.blocked,
                counts.stale,
                counts.unknown,
            )),
            Line::from(format!(
                "Provider: {} | Order: {} | Tab: filter  o: sort",
                fleet.filter, fleet.order,
            )),
        ];
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Fleet · saved observations ")
                    .borders(Borders::ALL),
            )
            .render(area, buf);
    }

    fn render_budget(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let Some(budget) = self.budget else {
            return;
        };
        let Some(summary) = budget.summary() else {
            return;
        };
        let color = match budget {
            MonitoredBudget::Ready {
                check_passes: true, ..
            } => Color::Green,
            MonitoredBudget::Failed { .. } => Color::Red,
            _ => Color::Yellow,
        };
        Paragraph::new(summary)
            .style(Style::default().fg(color))
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Budget monitoring ")
                    .borders(Borders::ALL),
            )
            .render(area, buf);
    }

    fn render_alerts(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        if self.alerts.is_empty() {
            return;
        }
        let lines: Vec<_> = self
            .alerts
            .iter()
            .take(3)
            .map(|alert| {
                Line::from(format!(
                    "{} {}",
                    alert.observed_at.format("%m-%d %H:%M"),
                    alert.message()
                ))
            })
            .collect();
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Recent quota alerts · UTC ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .render(area, buf);
    }

    /// Render errors panel.
    fn render_errors(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        if self.errors.is_empty() {
            return;
        }

        let error_lines: Vec<Line> = self
            .errors
            .iter()
            .map(|e| {
                Line::from(vec![
                    Span::styled("⚠ ", Style::default().fg(Color::Yellow)),
                    Span::raw(e.clone()),
                ])
            })
            .collect();

        let block = Block::default()
            .title(" Warnings ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow));

        let paragraph = Paragraph::new(error_lines).block(block);
        paragraph.render(area, buf);
    }

    /// Render the help overlay.
    fn render_help(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let mut help_text = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  caut dashboard - Keyboard Shortcuts",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("  Navigation:"),
            Line::from("    ↑/k, ↓/j      Move selection up/down"),
            Line::from("    ←/h, →/l      Move selection left/right"),
            Line::from(""),
            Line::from("  Actions:"),
            Line::from("    r, F5         Refresh data now"),
            Line::from("    Enter, Space  Toggle account details"),
            Line::from("    ?, F1         Toggle this help"),
            Line::from("    q, Esc        Quit"),
        ];
        if self.allow_selection {
            help_text.extend([
                Line::from(""),
                Line::from("  Saved account selection:"),
                Line::from("    s             Preview selected account as caut default"),
                Line::from("    y             Confirm the displayed preview"),
                Line::from("    n, Esc        Cancel the preview without changing it"),
                Line::from("  Applies to the next invocation using caut's default."),
                Line::from("  Existing provider sessions keep their current login."),
            ]);
        }
        if self.fleet.is_some() {
            help_text.extend([
                Line::from(""),
                Line::from("  Daemon fleet:"),
                Line::from("    Tab, Shift+Tab  Filter saved accounts by provider"),
                Line::from("    o               Order by headroom/name/recency"),
                Line::from("    H               Selected account’s seven-day history"),
                Line::from("  OK/Near/Limit describe reported quotas at observation."),
                Line::from("  Stale/partial/reset data cannot establish capacity."),
                Line::from("  This view does not select or change login credentials."),
            ]);
        }
        help_text.extend([
            Line::from(""),
            Line::from(Span::styled(
                "  Press any key to close",
                Style::default().fg(Color::DarkGray),
            )),
        ]);

        // Center the help box
        let help_width = if self.fleet.is_some() || self.allow_selection {
            64
        } else {
            50
        }
        .min(area.width);
        let help_height = u16::try_from(help_text.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(area.height);
        let x = area.x + (area.width.saturating_sub(help_width)) / 2;
        let y = area.y + (area.height.saturating_sub(help_height)) / 2;
        let help_area = Rect::new(x, y, help_width, help_height);

        let block = Block::default()
            .title(" Help ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .style(Style::default().bg(Color::Black));

        Clear.render(help_area, buf);
        let paragraph = Paragraph::new(help_text).block(block);
        paragraph.render(help_area, buf);
    }

    fn render_selection(&self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let Some((text, mode)) = self.selection else {
            return;
        };
        let dialog = selection_area(area, text);
        let can_confirm = selection_can_confirm(area, text);
        let title = if mode == SelectionMode::Preview {
            " Confirm caut default "
        } else {
            " Caut default selection "
        };
        let action = match mode {
            SelectionMode::Preview if can_confirm => "[y] Confirm   [n / Esc] Cancel",
            SelectionMode::Preview => "[n / Esc] Cancel",
            SelectionMode::Applying => "Applying; wait for the result",
            SelectionMode::Notice => "[Enter / Esc] Close",
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .style(Style::default().bg(Color::Black));
        let inner = block.inner(dialog);
        Clear.render(dialog, buf);
        block.render(dialog, buf);
        let sections = Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).split(inner);
        let text = if mode == SelectionMode::Preview && !can_confirm {
            "Enlarge terminal to review this change."
        } else {
            text
        };
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .render(sections[0], buf);
        Paragraph::new(action)
            .style(Style::default().fg(Color::Yellow))
            .wrap(Wrap { trim: false })
            .render(sections[1], buf);
    }
}

impl Widget for Dashboard<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        // Main layout: header, content, errors (if any), footer
        let has_errors = !self.errors.is_empty();
        #[allow(clippy::cast_possible_truncation)] // error count capped at 5
        let error_height = if has_errors {
            (self.errors.len() + 2).min(5) as u16
        } else {
            0
        };
        let alert_height = if self.alerts.is_empty() {
            0
        } else {
            u16::try_from(self.alerts.len().min(3)).unwrap_or(3) + 2
        };

        let constraints = [
            Constraint::Length(1), // Header
            Constraint::Length(if self.fleet.is_some() && self.history.is_none() {
                5
            } else {
                0
            }),
            Constraint::Min(0), // Provider panels
            Constraint::Length(
                if self
                    .budget
                    .is_some_and(|budget| !matches!(budget, MonitoredBudget::Disabled))
                {
                    3
                } else {
                    0
                },
            ),
            Constraint::Length(alert_height),
            Constraint::Length(error_height),
            Constraint::Length(1), // Footer
        ];

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);

        // Render header
        self.render_header(chunks[0], buf);
        self.render_fleet(chunks[1], buf);

        self.render_content(chunks[2], buf);
        self.render_budget(chunks[3], buf);
        self.render_alerts(chunks[4], buf);

        // Render errors if present
        if has_errors {
            self.render_errors(chunks[5], buf);
        }
        self.render_footer(chunks[6], buf);

        // Render help overlay if active
        if self.show_help {
            self.render_help(area, buf);
        }
        self.render_selection(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::make_test_provider_payload_minimal;
    use ratatui::buffer::Buffer;

    fn accounts(count: usize) -> Vec<ProviderPayload> {
        (0..count)
            .map(|index| {
                let mut payload = make_test_provider_payload_minimal("claude", "oauth");
                payload.account = Some(format!("account-{index}"));
                payload
            })
            .collect()
    }

    #[test]
    fn saved_default_confirmation_and_help_describe_future_caut_invocations() {
        let payloads = accounts(1);
        let area = Rect::new(0, 0, 100, 32);
        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &[], 0, None, false)
            .with_default_selection(true)
            .with_selection(
                "Selected saved account: work\nProvider: Codex\nCurrent caut default: personal\nApplies to the next caut invocation.",
                SelectionMode::Preview,
            )
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(text.contains("Confirm caut default"));
        assert!(text.contains("Selected saved account: work"));
        assert!(text.contains("[y] Confirm"));
        assert!(text.contains("[n / Esc] Cancel"));

        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &[], 0, None, true)
            .with_default_selection(true)
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(text.contains("Preview selected account as caut default"));
        assert!(text.contains("next invocation using caut's default"));
        assert!(text.contains("Existing provider sessions keep their current login"));
    }

    #[test]
    fn clipped_previews_and_in_flight_writes_never_offer_confirmation_or_cancellation() {
        let payloads = accounts(1);
        let preview =
            "Selected saved account: work\nProvider: Codex\nCurrent caut default: personal";
        for (width, height, enabled) in [
            (20, 8, false),
            (80, 8, false),
            (40, 14, true),
            (80, 24, true),
        ] {
            let area = Rect::new(0, 0, width, height);
            assert_eq!(selection_can_confirm(area, preview), enabled);
            let mut buffer = Buffer::empty(area);
            Dashboard::new(&payloads, &[], 0, None, false)
                .with_selection(preview, SelectionMode::Preview)
                .render(area, &mut buffer);
            let text: String = buffer
                .content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect();
            assert_eq!(text.contains("[y] Confirm"), enabled);
            if !enabled {
                assert!(text.contains("Enlarge terminal"));
            }
        }
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &[], 0, None, false)
            .with_selection(
                "Applying the confirmed caut default.",
                SelectionMode::Applying,
            )
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(text.contains("Applying; wait for the result"));
        assert!(!text.contains("[y] Confirm"));
        assert!(!text.contains("[n / Esc] Cancel"));
        assert!(!text.contains("[Enter / Esc] Close"));
    }

    #[test]
    fn selection_results_and_tiny_dialogs_render_without_hidden_actions_or_panics() {
        let payloads = accounts(1);
        for width in [0, 1, 20, 80] {
            for height in [0, 1, 8, 24] {
                let area = Rect::new(0, 0, width, height);
                let mut buffer = Buffer::empty(area);
                Dashboard::new(&payloads, &[], 0, None, false)
                    .with_selection(
                        "Saved account changed; refresh and preview again.",
                        SelectionMode::Notice,
                    )
                    .render(area, &mut buffer);
                if width == 80 && height == 24 {
                    let text: String = buffer
                        .content()
                        .iter()
                        .map(ratatui::buffer::Cell::symbol)
                        .collect();
                    assert!(text.contains("Saved account changed"));
                    assert!(text.contains("[Enter / Esc] Close"));
                    assert!(!text.contains("[y] Confirm"));
                    assert!(!text.contains("s: caut default"));
                }
            }
        }
    }

    #[test]
    fn direct_budget_configuration_status_is_visible_without_polluting_provider_errors() {
        let payloads = accounts(1);
        for (budget, expected) in [
            (
                MonitoredBudget::Starting,
                Some("checking current configuration"),
            ),
            (
                MonitoredBudget::Failed {
                    checked_at: chrono::Utc::now(),
                    error: "invalid budget limit".into(),
                },
                Some("spending is unknown | invalid budget limit"),
            ),
            (MonitoredBudget::Disabled, None),
        ] {
            let area = Rect::new(0, 0, 120, 25);
            let mut buffer = Buffer::empty(area);
            Dashboard::new(&payloads, &[], 0, None, false)
                .with_budget(&budget)
                .render(area, &mut buffer);
            let text: String = buffer
                .content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect();
            if let Some(expected) = expected {
                assert!(text.contains("Budget monitoring"), "{text}");
                assert!(text.contains(expected), "{text}");
            } else {
                assert!(
                    !text.contains("Budget monitoring"),
                    "removed budgets must leave no stale status"
                );
            }
        }
    }

    #[test]
    fn account_pages_keep_selected_panel_readable_and_last_row_aligned() {
        let payloads = accounts(9);
        let area = Rect::new(0, 0, 120, 28);
        let dashboard = Dashboard::new(&payloads, &[], 7, None, false);
        let (first, panels) = dashboard.calculate_grid(area);
        assert_eq!(first, 6);
        assert_eq!(panels.len(), 3);
        assert!(panels.iter().all(|panel| panel.height >= MIN_PANEL_HEIGHT));
        assert_eq!(panels[0].x, 0);
        assert_eq!(panels[1].x, 40);
        assert_eq!(panels[2].x, 80);

        let payloads = accounts(8);
        let dashboard = Dashboard::new(&payloads, &[], 7, None, false);
        let (first, panels) = dashboard.calculate_grid(area);
        assert_eq!(first, 6);
        assert_eq!(panels.len(), 2);
        assert_eq!(panels[0].width, 40);
        assert_eq!(panels[1].x, 40);
    }

    #[test]
    fn details_expand_only_the_selected_account() {
        let payloads = accounts(6);
        let area = Rect::new(0, 0, 80, 24);
        let dashboard = Dashboard::new(&payloads, &[], 4, None, false).with_details(true);
        assert_eq!(dashboard.calculate_grid(area), (4, vec![area]));
        let mut buffer = Buffer::empty(area);
        dashboard.render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(text.contains("account-4"));
        assert!(!text.contains("account-0"));
    }

    #[test]
    fn narrow_and_tiny_dashboards_keep_the_selected_account_in_range() {
        let payloads = accounts(6);
        for width in [0, 1, 20, 79, 80, 119, 120, 159, 160] {
            for height in [0, 1, 3, 14, 30] {
                let area = Rect::new(0, 0, width, height);
                let dashboard = Dashboard::new(&payloads, &[], 5, None, true);
                let (first, panels) = dashboard.calculate_grid(area);
                assert!(first <= 5 && first + panels.len() > 5);
                assert!(
                    panels
                        .iter()
                        .all(|panel| area.contains((panel.x, panel.y).into()) || panel.is_empty())
                );
                let mut buffer = Buffer::empty(area);
                dashboard.render(area, &mut buffer);
            }
        }
    }

    #[test]
    fn daemon_view_renders_saved_coverage_and_disconnect_state_at_small_sizes() {
        use crate::cli::args::DashboardArgs;
        use crate::error::CautError;
        use crate::tui::fleet::{DaemonSource, FleetState, parse_snapshot};
        use clap::Parser;

        let now = chrono::Utc::now();
        let observed = now - chrono::Duration::hours(2);
        let body = serde_json::json!({
            "schemaVersion":"caut.v1", "accounts":[{
                "account_id":"stable-account", "provider":"claude", "label":"work",
                "fetched_at":observed, "source":"oauth", "usage_complete":false,
                "usage":{"updatedAt":observed, "primary":{"usedPercent":25.0}}
            }]
        });
        let args = DashboardArgs::parse_from(["dashboard", "--daemon"]);
        let mut state = FleetState::new(DaemonSource::from_args(&args).unwrap());
        state.update(parse_snapshot(&body.to_string(), now).unwrap(), now);
        state.fail(&CautError::Config("offline".into()));
        let payloads = state.payloads();
        let fleet = state.view(now);
        let warnings = state.warnings();
        let area = Rect::new(0, 0, 100, 34);
        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &warnings, 0, Some(observed), false)
            .with_fleet(&fleet)
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        for expected in [
            "Fleet · saved observations",
            "Daemon unavailable",
            "Stale 1",
            "partial snapshot",
            "Account ID: stable-account",
            "Oldest observation",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        for (width, height) in [(0, 0), (1, 1), (30, 8), (80, 24)] {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            Dashboard::new(&payloads, &warnings, 0, Some(observed), true)
                .with_fleet(&fleet)
                .render(area, &mut buffer);
        }
    }

    #[test]
    fn selected_history_remains_readable_with_warnings_and_terminal_resizes() {
        use crate::core::provider::Provider;
        use crate::tui::fleet::AccountKey;
        use crate::tui::history::{AccountHistory, test_response};

        let payloads = accounts(2);
        let key = AccountKey {
            provider: Provider::Claude,
            id: "selected-registry-id".into(),
        };
        let mut history = HistoryState::new(key.clone());
        history.complete(AccountHistory::parse(
            &test_response(&key).to_string(),
            &key,
        ));
        history.complete(Err(crate::error::CautError::Config(
            "daemon offline".into(),
        )));
        let warnings = vec!["Daemon unavailable".into()];
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &warnings, 1, None, false)
            .with_details(true)
            .with_history(&history, false)
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        for expected in [
            "account-1",
            "selected-registry-id",
            "2026-11-24",
            "2026-11-30",
            "5.75",
            "older saved read",
            "· unknown",
            "H: quota details",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("account-0"));
        for (width, height) in [(0, 0), (1, 1), (30, 8), (40, 24), (120, 40)] {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            Dashboard::new(&payloads, &warnings, 1, None, false)
                .with_details(true)
                .with_history(&history, false)
                .render(area, &mut buffer);
            if width == 40 {
                let text: String = buffer
                    .content()
                    .iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect();
                assert!(text.contains("11-30"));
                assert!(text.contains("5.75"));
            }
        }
    }

    #[test]
    fn recent_alerts_are_bounded_dated_and_separate_from_provider_errors() {
        use crate::core::quota_alerts::AlertCondition;
        let payloads = accounts(2);
        let alerts: Vec<_> = (0..5)
            .map(|index| QuotaAlert {
                provider: "claude".into(),
                source: "oauth".into(),
                account: None,
                quota: format!("quota {index}"),
                observed_at: "2026-11-30T12:00:00Z".parse().unwrap(),
                used_percent: 95.0,
                resets_at: None,
                condition: AlertCondition::Threshold { percent: 95 },
                scope_key: "private-scope-key".into(),
            })
            .collect();
        let errors = vec!["provider fetch failed".into()];
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        Dashboard::new(&payloads, &errors, 1, None, false)
            .with_alerts(&alerts)
            .render(area, &mut buffer);
        let text: String = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        for expected in [
            "Recent quota alerts",
            "UTC",
            "11-30 12:00",
            "95% threshold reached",
            "quota 0",
            "quota 2",
            "provider fetch failed",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("quota 3"));
        assert!(!text.contains("private-scope-key"));
        for (width, height) in [(0, 0), (1, 1), (30, 8), (80, 24)] {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            Dashboard::new(&payloads, &errors, 1, None, false)
                .with_alerts(&alerts)
                .render(area, &mut buffer);
        }
    }
}
