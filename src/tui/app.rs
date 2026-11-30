//! Application state and main event loop for the TUI dashboard.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use crate::cli::args::UsageArgs;
use crate::cli::usage::{UsageResults, fetch_usage};
use crate::core::models::ProviderPayload;
use crate::error::{CautError, Result};

use super::Tui;
use super::dashboard::{Dashboard, grid_columns};
use super::event::{Event, EventHandler, KeyAction};
use super::provider_panel::account_label;

/// Result type for the app.
pub type AppResult<T> = std::result::Result<T, CautError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelView {
    Grid,
    Details,
}

/// Application state for the TUI dashboard.
pub struct App {
    /// Usage command arguments.
    args: UsageArgs,
    /// Current provider payloads.
    payloads: Vec<ProviderPayload>,
    /// Current error messages.
    errors: Vec<String>,
    /// Currently selected panel index.
    selected: usize,
    /// Columns in the last rendered layout, also used by keyboard navigation.
    columns: usize,
    /// Show the account grid or expand the selected account.
    view: PanelView,
    /// Oldest displayed observation timestamp, including cached results.
    last_update: Option<DateTime<Utc>>,
    /// Refresh interval in seconds.
    refresh_interval: Duration,
    /// Last refresh time.
    last_refresh: Instant,
    /// Whether to show help overlay.
    show_help: bool,
    /// Whether the app should quit.
    should_quit: bool,
    /// Whether a refresh is pending.
    refresh_pending: bool,
}

impl App {
    /// Create a new application instance.
    ///
    #[must_use]
    pub fn new(args: UsageArgs, refresh_interval_secs: u64) -> Self {
        Self {
            args,
            payloads: Vec::new(),
            errors: Vec::new(),
            selected: 0,
            columns: 1,
            view: PanelView::Grid,
            last_update: None,
            refresh_interval: Duration::from_secs(refresh_interval_secs),
            last_refresh: Instant::now(),
            show_help: false,
            should_quit: false,
            // run() starts the initial fetch. Nothing is in flight until then.
            refresh_pending: false,
        }
    }

    /// Run the application event loop.
    ///
    /// # Errors
    ///
    /// Returns an error if rendering or event handling fails.
    pub async fn run(mut self, terminal: &mut Tui) -> Result<()> {
        let event_handler = EventHandler::new(100); // 100ms tick rate
        let (tx, mut rx) = mpsc::channel::<UsageResults>(1);

        // Initial fetch
        self.spawn_fetch(tx.clone());

        while !self.should_quit {
            // Render the current state
            terminal
                .draw(|frame| {
                    self.columns = if self.view == PanelView::Details {
                        1
                    } else {
                        grid_columns(frame.area().width)
                            .min(self.payloads.len())
                            .max(1)
                    };
                    let dashboard = Dashboard::new(
                        &self.payloads,
                        &self.errors,
                        self.selected,
                        self.last_update,
                        self.show_help,
                    )
                    .with_details(self.view == PanelView::Details);
                    frame.render_widget(dashboard, frame.area());
                })
                .map_err(CautError::Io)?;

            // Handle events
            match event_handler.next() {
                Ok(Event::Key(key)) => {
                    let action = KeyAction::from_key_event(key);
                    self.handle_action(action, tx.clone());
                }
                Ok(Event::Tick) => {
                    // Check for fetch results
                    if let Ok(results) = rx.try_recv() {
                        self.update_from_results(results);
                    }

                    // Check if we need to refresh
                    if self.last_refresh.elapsed() >= self.refresh_interval {
                        self.spawn_fetch(tx.clone());
                    }
                }
                Ok(Event::Resize(_, _) | Event::Mouse(_)) => {
                    // Terminal will be redrawn on next iteration; mouse events ignored
                }
                Err(e) => {
                    // Log but don't crash on event errors
                    tracing::warn!("Event error: {e}");
                }
            }
        }

        Ok(())
    }

    /// Handle a key action.
    fn handle_action(&mut self, action: KeyAction, tx: mpsc::Sender<UsageResults>) {
        // If help is shown, any key dismisses it
        if self.show_help && action != KeyAction::None {
            self.show_help = false;
            return;
        }

        match action {
            KeyAction::Quit => {
                self.should_quit = true;
            }
            KeyAction::Refresh => {
                self.spawn_fetch(tx);
            }
            KeyAction::Up => {
                self.move_selection_vertical(-1);
            }
            KeyAction::Down => {
                self.move_selection_vertical(1);
            }
            KeyAction::Left => {
                self.move_selection_horizontal(-1);
            }
            KeyAction::Right => {
                self.move_selection_horizontal(1);
            }
            KeyAction::Help => {
                self.show_help = !self.show_help;
            }
            KeyAction::Select => {
                if !self.payloads.is_empty() {
                    self.view = match self.view {
                        PanelView::Grid => PanelView::Details,
                        PanelView::Details => PanelView::Grid,
                    };
                }
            }
            KeyAction::None => {}
        }
    }

    /// Move through actual grid rows, including an incomplete final row.
    const fn move_selection_vertical(&mut self, delta: i32) {
        if self.payloads.is_empty() {
            return;
        }

        if delta < 0 {
            if let Some(selected) = self.selected.checked_sub(self.columns) {
                self.selected = selected;
            }
        } else if delta > 0 {
            let next_row_start = (self.selected / self.columns + 1) * self.columns;
            if next_row_start < self.payloads.len() {
                let next = self.selected.saturating_add(self.columns);
                self.selected = if next < self.payloads.len() {
                    next
                } else {
                    self.payloads.len() - 1
                };
            }
        }
    }

    /// Move within a row without wrapping into another account row.
    const fn move_selection_horizontal(&mut self, delta: i32) {
        if self.payloads.is_empty() {
            return;
        }

        let column = self.selected % self.columns;
        if delta < 0 && column > 0 {
            self.selected -= 1;
        } else if delta > 0 && column + 1 < self.columns && self.selected + 1 < self.payloads.len()
        {
            self.selected += 1;
        }
    }

    /// Spawn a background fetch task.
    fn spawn_fetch(&mut self, tx: mpsc::Sender<UsageResults>) {
        if self.refresh_pending {
            return; // Already fetching
        }

        self.refresh_pending = true;
        self.last_refresh = Instant::now();

        let args = self.args.clone();
        tokio::spawn(async move {
            let results = fetch_usage(&args).await;
            match results {
                Ok(results) => {
                    let _ = tx.send(results).await;
                }
                Err(e) => {
                    // Send empty results with error
                    let _ = tx
                        .send(UsageResults {
                            payloads: Vec::new(),
                            errors: vec![e.to_string()],
                        })
                        .await;
                }
            }
        });
    }

    /// Update state from fetch results.
    fn update_from_results(&mut self, results: UsageResults) {
        self.refresh_pending = false;

        // Only update payloads if we got some (preserve stale data on error)
        if !results.payloads.is_empty() {
            let selected = self.payloads.get(self.selected).and_then(|previous| {
                results.payloads.iter().position(|payload| {
                    payload.provider == previous.provider
                        && account_label(payload) == account_label(previous)
                })
            });
            self.payloads = results.payloads;
            self.last_update = self
                .payloads
                .iter()
                .map(|payload| payload.usage.updated_at)
                .min();

            self.selected = selected.unwrap_or_else(|| self.selected.min(self.payloads.len() - 1));
        } else if !results.errors.is_empty() {
            // A retained observation is useful, but its old prediction must not
            // look like a newly computed estimate after a failed refresh.
            for payload in &mut self.payloads {
                payload.forecasts = None;
            }
        }

        self.errors = results.errors;
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::core::models::UsageCacheInfo;
    use crate::test_utils::make_test_provider_payload_minimal;

    fn test_args() -> UsageArgs {
        // Invalid provider selection returns a real fetch error before any
        // provider can be contacted, so lifecycle tests require no credentials.
        UsageArgs::try_parse_from(["caut", "--provider", "invalid-provider"])
            .expect("parse usage arguments")
    }

    #[tokio::test]
    async fn initial_fetch_runs_and_manual_refresh_recovers_after_error() {
        let mut app = App::new(test_args(), 30);
        let (tx, mut rx) = mpsc::channel(1);
        assert!(!app.refresh_pending);

        app.spawn_fetch(tx.clone());
        assert!(app.refresh_pending);
        app.handle_action(KeyAction::Refresh, tx.clone());
        assert_eq!(tx.strong_count(), 2, "only one background fetch is active");

        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("initial fetch must complete")
            .expect("initial result");
        assert!(result.payloads.is_empty());
        assert_ne!(result.errors, Vec::<String>::new());
        app.update_from_results(result);
        assert!(!app.refresh_pending);
        assert_ne!(app.errors, Vec::<String>::new());

        app.handle_action(KeyAction::Refresh, tx);
        assert!(app.refresh_pending);
        let retry = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("manual retry must complete")
            .expect("retry result");
        app.update_from_results(retry);
        assert!(!app.refresh_pending);
    }

    #[test]
    fn cached_results_keep_their_observation_age() {
        let mut app = App::new(test_args(), 30);
        let observed_at = Utc::now() - chrono::Duration::hours(2);
        let mut cached = make_test_provider_payload_minimal("codex", "cli");
        cached.usage.updated_at = observed_at;
        cached.cache = Some(UsageCacheInfo {
            cached_at: observed_at,
            age_seconds: 7_200,
            stale: true,
            reason: "fallback".to_string(),
            fetch_error: Some("network unavailable".to_string()),
        });
        let fresh = make_test_provider_payload_minimal("claude", "oauth");
        app.update_from_results(UsageResults {
            payloads: vec![fresh, cached],
            errors: Vec::new(),
        });
        assert_eq!(app.last_update, Some(observed_at));

        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["refresh failed".to_string()],
        });
        assert_eq!(app.payloads.len(), 2);
        assert_eq!(app.last_update, Some(observed_at));
        assert_eq!(app.errors, ["refresh failed"]);
    }

    #[test]
    fn construction_accepts_large_refresh_intervals_without_overflow() {
        let app = App::new(test_args(), u64::MAX);
        assert_eq!(app.refresh_interval, Duration::from_secs(u64::MAX));
        assert!(!app.refresh_pending);
    }

    fn account(provider: &str, label: &str) -> ProviderPayload {
        let mut payload = make_test_provider_payload_minimal(provider, "oauth");
        payload.account = Some(label.to_string());
        payload
    }

    #[test]
    fn selection_tracks_the_account_across_reordering_and_source_changes() {
        let mut app = App::new(test_args(), 30);
        app.payloads = vec![
            account("claude", "personal"),
            account("claude", "work"),
            account("codex", "work"),
        ];
        app.selected = 1;
        let mut selected = account("claude", "work");
        selected.source = "web".to_string();
        app.update_from_results(UsageResults {
            payloads: vec![
                account("codex", "work"),
                account("claude", "personal"),
                selected,
            ],
            errors: Vec::new(),
        });
        assert_eq!(app.selected, 2);
        assert_eq!(app.payloads[app.selected].provider, "claude");

        app.update_from_results(UsageResults {
            payloads: vec![account("claude", "personal")],
            errors: vec!["claude (work): unavailable".to_string()],
        });
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn navigation_follows_responsive_columns_and_incomplete_rows() {
        let mut app = App::new(test_args(), 30);
        app.payloads = (0..8).map(|i| account("claude", &i.to_string())).collect();
        for (width, next) in [(40, 3), (80, 4), (120, 5), (160, 6)] {
            app.columns = grid_columns(width);
            app.selected = 2;
            app.move_selection_vertical(1);
            assert_eq!(app.selected, next, "navigation at width {width}");
            app.move_selection_vertical(-1);
            assert_eq!(app.selected, 2);
        }

        app.columns = 3;
        app.selected = 5;
        app.move_selection_horizontal(1);
        assert_eq!(app.selected, 5, "right does not wrap into the next row");
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7, "down selects the last remaining column");
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7);
        app.move_selection_horizontal(-1);
        assert_eq!(app.selected, 6);
        app.move_selection_horizontal(-1);
        assert_eq!(app.selected, 6, "left stays in the same row");

        app.columns = 1;
        app.move_selection_horizontal(1);
        assert_eq!(app.selected, 6);
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7);
    }

    #[test]
    fn failed_refresh_keeps_observations_but_drops_old_forecasts() {
        use crate::core::prediction::UsageForecasts;

        let mut app = App::new(test_args(), 30);
        let mut payload = account("claude", "work");
        payload.forecasts = Some(UsageForecasts {
            forecast_as_of: Utc::now(),
            primary_forecast: None,
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        });
        app.update_from_results(UsageResults {
            payloads: vec![payload],
            errors: Vec::new(),
        });
        let observed_at = app.last_update;
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["fetch unavailable".to_string()],
        });
        assert_eq!(app.payloads.len(), 1);
        assert_eq!(app.last_update, observed_at);
        assert!(app.payloads[0].forecasts.is_none());
    }

    #[test]
    fn enter_opens_and_closes_selected_account_details() {
        let mut app = App::new(test_args(), 30);
        let (tx, _rx) = mpsc::channel(1);
        app.handle_action(KeyAction::Select, tx.clone());
        assert_eq!(app.view, PanelView::Grid);
        app.payloads = vec![account("claude", "work")];
        app.handle_action(KeyAction::Select, tx.clone());
        assert_eq!(app.view, PanelView::Details);
        app.handle_action(KeyAction::Select, tx);
        assert_eq!(app.view, PanelView::Grid);
    }
}
